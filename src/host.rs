//! This host's label and description, set with `babysit host-label` and
//! `babysit host-description`. Hosts are addressed by their `ts://<name>`
//! (the tailnet node name). The label is what people call the machine ("Work
//! Mac"); the description is one line saying what the host is for and how it
//! may be used ("T4 GPU; GPU builds and tests"). `babysit hosts` and
//! babysit-app show both, and agents read them to choose where to run.
//!
//! The host keeps its own (`<root>/host-label`, `<root>/host-description`),
//! so every client that asks it sees the same: `babysit __remote-info`
//! reports them, which `babysit hosts` reads when it probes each host, and
//! `babysit tailnet status --json` reports this host's. They are read on every
//! request, so a change applies without restarting `babysit serve`.

use crate::paths::Babysit;
use crate::session::normalize_title;
use anyhow::{Context, Result, anyhow};
use std::path::PathBuf;

/// A line of text this host keeps about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// A human-readable name for the machine.
    Label,
    /// What the host is for and how it may be used.
    Description,
}

impl Field {
    /// The JSON key and the word used in messages.
    pub fn key(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Description => "description",
        }
    }

    fn path(self, bs: &Babysit) -> PathBuf {
        match self {
            Self::Label => bs.host_label_path(),
            Self::Description => bs.host_description_path(),
        }
    }
}

/// This host's `field`, if set. A missing or blank file means none; a
/// hand-edited one is normalized as a session title is (one line, at most 200
/// characters).
pub fn read(bs: &Babysit, field: Field) -> Option<String> {
    let bytes = std::fs::read(field.path(bs)).ok()?;
    normalize_title(&String::from_utf8_lossy(&bytes))
}

/// Set this host's `field`, normalized as a session title (control characters
/// become spaces, whitespace runs collapse, cut to 200 characters); empty is
/// an error. Written atomically. Returns the stored text.
pub fn write(bs: &Babysit, field: Field, text: &str) -> Result<String> {
    let key = field.key();
    let text = normalize_title(text).ok_or_else(|| anyhow!("the {key} must not be empty"))?;
    let path = field.path(bs);
    std::fs::create_dir_all(bs.root())
        .with_context(|| format!("creating {}", bs.root().display()))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, text.as_bytes()).with_context(|| format!("writing the host {key}"))?;
    if let Err(error) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("writing the host {key}"));
    }
    Ok(text)
}

/// Remove this host's `field`. None set is fine.
pub fn clear(bs: &Babysit, field: Field) -> Result<()> {
    match std::fs::remove_file(field.path(bs)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing the host {}", field.key())),
    }
}

/// `babysit host-label` / `babysit host-description`: set (`text`), clear
/// (`clear`) or show this host's `field`. `json` prints `{"<key>": …}` (null
/// without one).
pub fn command(
    bs: &Babysit,
    field: Field,
    text: Option<String>,
    clear_it: bool,
    json: bool,
) -> Result<()> {
    let value = match (text, clear_it) {
        (Some(text), _) => Some(write(bs, field, &text)?),
        (None, true) => {
            clear(bs, field)?;
            None
        }
        (None, false) => read(bs, field),
    };
    if json {
        println!("{}", serde_json::json!({ field.key(): value }));
    } else if let Some(value) = value {
        println!("{value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_read_and_clear() {
        let dir = std::env::temp_dir().join(format!("babysit-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bs = Babysit::new(dir.join(".babysit"));
        for field in [Field::Label, Field::Description] {
            assert_eq!(read(&bs, field), None);
            assert_eq!(write(&bs, field, "  Work\n Mac ").unwrap(), "Work Mac");
            assert_eq!(read(&bs, field).as_deref(), Some("Work Mac"));
            assert!(write(&bs, field, " \t ").is_err());
            assert_eq!(read(&bs, field).as_deref(), Some("Work Mac"), "kept");
        }
        // The two are independent.
        write(&bs, Field::Description, "T4 GPU; GPU builds and tests").unwrap();
        clear(&bs, Field::Label).unwrap();
        assert_eq!(read(&bs, Field::Label), None);
        assert_eq!(
            read(&bs, Field::Description).as_deref(),
            Some("T4 GPU; GPU builds and tests")
        );
        clear(&bs, Field::Label).unwrap();
        // A blank file is none.
        std::fs::write(bs.host_description_path(), "  \n").unwrap();
        assert_eq!(read(&bs, Field::Description), None);
        // Long text is cut to 200 characters.
        let long = "あ".repeat(250);
        assert_eq!(
            write(&bs, Field::Description, &long)
                .unwrap()
                .chars()
                .count(),
            200
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
