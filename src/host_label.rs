//! This host's label: a human-readable name for the machine, set with
//! `babysit host-label`. Hosts are addressed by their `ts://<name>` (the
//! tailnet node name); the label is what people call the machine ("Work
//! Mac"), shown by `babysit hosts` and babysit-app, and something to tell an
//! agent, which still uses the host to reach it.
//!
//! The host keeps its own label (`<root>/host-label`), so every client that
//! asks it sees the same one: `babysit __remote-info` reports it, which
//! `babysit hosts` reads when it probes each host, and `babysit tailnet
//! status --json` reports this host's.

use crate::paths::Babysit;
use crate::session::normalize_title;
use anyhow::{Context, Result, anyhow};

/// This host's label, if set. A missing or blank file means none; a
/// hand-edited one is normalized as a title is (one line, at most 200
/// characters).
pub fn read(bs: &Babysit) -> Option<String> {
    let bytes = std::fs::read(bs.host_label_path()).ok()?;
    normalize_title(&String::from_utf8_lossy(&bytes))
}

/// Set this host's label, normalized as a session title (control characters
/// become spaces, whitespace runs collapse, cut to 200 characters); empty is
/// an error. Written atomically. Returns the stored label.
pub fn write(bs: &Babysit, label: &str) -> Result<String> {
    let label = normalize_title(label).ok_or_else(|| anyhow!("label must not be empty"))?;
    let path = bs.host_label_path();
    std::fs::create_dir_all(bs.root())
        .with_context(|| format!("creating {}", bs.root().display()))?;
    let tmp = path.with_file_name(format!("host-label.tmp-{}", std::process::id()));
    std::fs::write(&tmp, label.as_bytes()).context("writing the host label")?;
    if let Err(error) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).context("writing the host label");
    }
    Ok(label)
}

/// Remove this host's label. None set is fine.
pub fn clear(bs: &Babysit) -> Result<()> {
    match std::fs::remove_file(bs.host_label_path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("removing the host label"),
    }
}

/// `babysit host-label`: set (`text`), clear (`clear`) or show this host's
/// label. `json` prints `{"label": …}` (null without one).
pub fn command(bs: &Babysit, text: Option<String>, clear_it: bool, json: bool) -> Result<()> {
    let label = match (text, clear_it) {
        (Some(text), _) => Some(write(bs, &text)?),
        (None, true) => {
            clear(bs)?;
            None
        }
        (None, false) => read(bs),
    };
    if json {
        println!("{}", serde_json::json!({ "label": label }));
    } else if let Some(label) = label {
        println!("{label}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_read_and_clear() {
        let dir = std::env::temp_dir().join(format!("babysit-host-label-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bs = Babysit::new(dir.join(".babysit"));
        assert_eq!(read(&bs), None);
        assert_eq!(write(&bs, "  Work\n Mac ").unwrap(), "Work Mac");
        assert_eq!(read(&bs).as_deref(), Some("Work Mac"));
        assert!(write(&bs, " \t ").is_err());
        assert_eq!(read(&bs).as_deref(), Some("Work Mac"), "kept");
        clear(&bs).unwrap();
        assert_eq!(read(&bs), None);
        clear(&bs).unwrap();
        // A blank file is no label.
        std::fs::write(bs.host_label_path(), "  \n").unwrap();
        assert_eq!(read(&bs), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
