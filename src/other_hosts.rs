//! Sessions on the other babysit hosts, for `babysit parent`: a parent link
//! is a bare id, and ids name sessions across hosts, so a parent or ancestor
//! that is not on this host is looked up in every other host's `list --json`.
//! Nothing locks those registries: the answer is a snapshot (see
//! docs/concepts.md "Parents").

use crate::paths::Babysit;
use serde_json::Value;
use std::collections::HashMap;

/// A session on another host, as its `list --json` row reports it.
pub(crate) struct Remote {
    /// `ts://<name>`.
    pub host: String,
    pub parent: Option<String>,
    /// Not finished, with a live worker (`alive`, as `is_owner_alive` here).
    pub running: bool,
}

/// The other hosts' listings, read once, the first time an id is not on this
/// host.
#[derive(Default)]
pub(crate) struct OtherHosts {
    listings: Option<Listings>,
}

#[derive(Default)]
struct Listings {
    /// Each readable host (`ts://<name>`) with its rows by id.
    readable: Vec<(String, HashMap<String, Value>)>,
    /// Each host that could not be read, with why.
    unreadable: Vec<(String, String)>,
    /// Why the hosts could not be listed at all.
    no_hosts: Option<String>,
}

impl OtherHosts {
    /// The session `id` on another host, or why it cannot be found: a
    /// phrase that completes "cannot find X: ".
    pub(crate) async fn find(&mut self, bs: &Babysit, id: &str) -> Result<Remote, String> {
        if self.listings.is_none() {
            self.listings = Some(load(bs).await);
        }
        let listings = self.listings.as_ref().expect("loaded above");
        if let Some(error) = &listings.no_hosts {
            return Err(format!(
                "it is not on this host, and the other babysit hosts cannot be listed: {error}"
            ));
        }
        let found: Vec<(&String, &Value)> = listings
            .readable
            .iter()
            .filter_map(|(host, rows)| rows.get(id).map(|row| (host, row)))
            .collect();
        match found.as_slice() {
            [(host, row)] => Ok(Remote {
                host: (*host).clone(),
                parent: row["parent"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map(str::to_string),
                running: is_running(row),
            }),
            [] if listings.unreadable.is_empty() => {
                Err("no babysit host has it (this one included)".into())
            }
            [] => Err(format!(
                "it is not on this host or a reachable babysit host; could not read {}",
                listings
                    .unreadable
                    .iter()
                    .map(|(host, why)| format!("{host} ({why})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            _ => Err(format!(
                "it is on more than one host ({})",
                found
                    .iter()
                    .map(|(host, _)| host.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

/// `alive`: the session has not finished and its worker is alive (as
/// `is_owner_alive` decides for a session here); without it, the state.
fn is_running(row: &Value) -> bool {
    match row["alive"].as_bool() {
        Some(alive) => alive,
        None => matches!(row["state"].as_str(), Some("starting" | "running")),
    }
}

/// Every other babysit host's sessions: offline hosts and failed reads are
/// recorded as unreadable, as is a babysit too old to report parents.
#[cfg(feature = "tailnet")]
async fn load(bs: &Babysit) -> Listings {
    let hosts = match crate::tailnet::serve::hosts(bs).await {
        Ok(hosts) => hosts,
        Err(error) => {
            return Listings {
                no_hosts: Some(format!("{error:#}")),
                ..Listings::default()
            };
        }
    };
    let mut reads = tokio::task::JoinSet::new();
    for host in hosts {
        let target = format!("{}{}", crate::tailnet::HOST_SCHEME, host.name);
        let bs = bs.clone();
        reads.spawn(async move {
            let rows = if host.online == Some(false) {
                Err("offline".to_string())
            } else {
                read_rows(&bs, &target).await
            };
            (target, rows)
        });
    }
    let mut listings = Listings::default();
    while let Some(read) = reads.join_next().await {
        match read {
            Ok((host, Ok(rows))) => listings.readable.push((host, rows)),
            Ok((host, Err(why))) => listings.unreadable.push((host, why)),
            Err(error) => listings
                .unreadable
                .push(("a babysit host".into(), format!("{error}"))),
        }
    }
    listings.readable.sort_by(|a, b| a.0.cmp(&b.0));
    listings.unreadable.sort();
    listings
}

#[cfg(not(feature = "tailnet"))]
async fn load(_bs: &Babysit) -> Listings {
    Listings {
        no_hosts: Some("babysit is built without the tailnet feature".into()),
        ..Listings::default()
    }
}

/// `host`'s `list --json` rows by id.
#[cfg(feature = "tailnet")]
async fn read_rows(bs: &Babysit, host: &str) -> Result<HashMap<String, Value>, String> {
    let args = ["list".to_string(), "--json".to_string()];
    let output = crate::remote::capture(bs, host, &args)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if !output.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let why = stderr.lines().last().unwrap_or_default().trim();
        return Err(if why.is_empty() {
            format!("list failed (exit {})", output.code)
        } else {
            why.to_string()
        });
    }
    rows_by_id(&output.stdout)
}

/// Parse a `list --json` listing. A row without `parent` comes from a
/// babysit older than 0.25.0, which cannot tell its sessions' parents.
#[cfg_attr(not(feature = "tailnet"), allow(dead_code))]
fn rows_by_id(stdout: &[u8]) -> Result<HashMap<String, Value>, String> {
    let invalid = || "invalid `list --json` output".to_string();
    let rows: Vec<Value> = serde_json::from_slice(stdout).map_err(|_| invalid())?;
    let mut by_id = HashMap::with_capacity(rows.len());
    for row in rows {
        let Some(id) = row["id"].as_str() else {
            return Err(invalid());
        };
        if row.get("parent").is_none() {
            return Err("babysit there is older than 0.25.0 and does not report parents".into());
        }
        by_id.insert(id.to_string(), row);
    }
    Ok(by_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_need_ids_and_parents() {
        let rows = rows_by_id(
            br#"[{"id": "a", "parent": null, "state": "starting", "alive": true},
                 {"id": "b", "parent": "a", "state": "exited", "alive": false}]"#,
        )
        .unwrap();
        assert!(is_running(&rows["a"]));
        assert!(!is_running(&rows["b"]));
        assert!(
            rows_by_id(br#"[{"id": "a", "state": "running"}]"#)
                .unwrap_err()
                .contains("older than 0.25.0")
        );
        assert!(rows_by_id(br#"[{"parent": null}]"#).is_err());
        assert!(rows_by_id(b"not json").is_err());
        assert!(rows_by_id(b"[]").unwrap().is_empty());
    }

    #[test]
    fn a_row_without_alive_is_running_by_its_state() {
        assert!(is_running(&serde_json::json!({"state": "running"})));
        assert!(is_running(&serde_json::json!({"state": "starting"})));
        assert!(!is_running(
            &serde_json::json!({"state": "running", "alive": false})
        ));
        assert!(!is_running(&serde_json::json!({"state": "exited"})));
    }

    #[tokio::test]
    async fn found_ambiguous_and_missing_ids() {
        let rows = |json: &[u8]| rows_by_id(json).unwrap();
        let mut others = OtherHosts {
            listings: Some(Listings {
                readable: vec![
                    (
                        "ts://a".into(),
                        rows(br#"[{"id": "p", "parent": "q", "alive": true}, {"id": "x", "parent": null}]"#),
                    ),
                    (
                        "ts://b".into(),
                        rows(br#"[{"id": "x", "parent": null}]"#),
                    ),
                ],
                unreadable: vec![],
                no_hosts: None,
            }),
        };
        let bs = Babysit::new(std::env::temp_dir());
        let p = others.find(&bs, "p").await.unwrap();
        assert_eq!(p.host, "ts://a");
        assert_eq!(p.parent.as_deref(), Some("q"));
        assert!(p.running);
        let error = others.find(&bs, "x").await.err().unwrap();
        assert!(error.contains("ts://a, ts://b"), "{error}");
        let error = others.find(&bs, "gone").await.err().unwrap();
        assert!(error.contains("no babysit host"), "{error}");
        others.listings.as_mut().unwrap().unreadable = vec![("ts://c".into(), "offline".into())];
        let error = others.find(&bs, "gone").await.err().unwrap();
        assert!(error.contains("ts://c (offline)"), "{error}");
    }
}
