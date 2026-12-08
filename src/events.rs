//! Machine-readable registry observation over a single local or SSH connection.

use crate::{Babysit, SessionInfo, run};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const EVENTS_PROTOCOL: u32 = 1;

#[derive(Deserialize)]
struct SyncRequest {
    sync: u64,
}

impl Babysit {
    pub async fn events(&self, interval: &str) -> Result<()> {
        let period = run::parse_duration(interval)?;
        ensure!(!period.is_zero(), "events interval must be positive");
        let mut input = BufReader::new(tokio::io::stdin()).lines();
        let mut output = tokio::io::stdout();
        emit(&mut output, json!({"type": "hello", "protocol": EVENTS_PROTOCOL, "version": env!("CARGO_PKG_VERSION")})).await?;

        let sessions = self.list_sessions().await?;
        emit(
            &mut output,
            json!({"type": "snapshot", "sessions": sessions}),
        )
        .await?;
        let mut previous = index(sessions);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let sync = tokio::select! {
                _ = ticker.tick() => None,
                line = input.next_line() => {
                    let Some(line) = line? else { return Ok(()); };
                    match serde_json::from_str::<SyncRequest>(&line) {
                        Ok(request) => Some(request.sync),
                        Err(error) => {
                            emit(&mut output, json!({"type": "error", "message": error.to_string()})).await?;
                            continue;
                        }
                    }
                }
            };
            let sessions = self.list_sessions().await?;
            for session in &sessions {
                if previous.remove(&session.id).as_ref() != Some(session) {
                    emit(&mut output, json!({"type": "changed", "session": session})).await?;
                }
            }
            for id in previous.keys() {
                emit(&mut output, json!({"type": "removed", "id": id})).await?;
            }
            previous = index(sessions);
            if let Some(sync) = sync {
                emit(&mut output, json!({"type": "synced", "sync": sync})).await?;
            }
        }
    }
}

fn index(sessions: Vec<SessionInfo>) -> HashMap<String, SessionInfo> {
    sessions
        .into_iter()
        .map(|session| (session.id.clone(), session))
        .collect()
}

async fn emit(output: &mut (impl AsyncWrite + Unpin), event: serde_json::Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&event)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(())
}
