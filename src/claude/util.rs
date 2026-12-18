//! Small helpers shared by the MCP server and the hooks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// A duration in babysit's grammar (`500ms`, `30s`, `10m`, `2h`, `1d`; a
/// bare number is seconds): its amount, unit and milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedDuration {
    pub amount: f64,
    pub unit: &'static str,
    pub ms: i64,
}

pub fn parse_duration(value: Option<&str>) -> Option<ParsedDuration> {
    let text = value?.trim();
    let digits_end = text
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.'))
        .map_or(text.len(), |(i, _)| i);
    let (number, rest) = text.split_at(digits_end);
    // `\d+(?:\.\d+)?`
    let mut parts = number.splitn(2, '.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next();
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let amount: f64 = number.parse().ok()?;
    if !amount.is_finite() {
        return None;
    }
    let (unit, factor): (&'static str, f64) = match rest.trim().to_ascii_lowercase().as_str() {
        "" | "s" => ("s", 1_000.0),
        "ms" => ("ms", 1.0),
        "m" => ("m", 60_000.0),
        "h" => ("h", 3_600_000.0),
        "d" => ("d", 86_400_000.0),
        _ => return None,
    };
    Some(ParsedDuration {
        amount,
        unit,
        ms: (amount * factor).round() as i64,
    })
}

pub fn parse_duration_ms(value: Option<&str>) -> Option<i64> {
    parse_duration(value).map(|d| d.ms)
}

/// An idle grace in ms, or None when reaping is disabled (none/off/0 or invalid).
pub fn reap_grace_ms(value: Option<&str>) -> Option<i64> {
    let value = value?;
    if matches!(value.trim().to_ascii_lowercase().as_str(), "none" | "off") {
        return None;
    }
    parse_duration_ms(Some(value)).filter(|ms| *ms != 0)
}

pub fn fmt_duration(ms: i64) -> String {
    let total = ((ms as f64) / 1000.0).round().max(0.0) as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

fn datetime(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

/// `2026-12-18T11:14:43Z`.
pub fn iso_seconds(ms: i64) -> String {
    datetime(ms).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `2026-12-18T11:14:43.027Z` (JavaScript's `toISOString`).
pub fn iso_millis(ms: i64) -> String {
    datetime(ms).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// An RFC 3339 time as epoch milliseconds.
pub fn parse_time_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp_millis())
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Shell-quote one word for display.
pub fn shq(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// A number as JavaScript prints it (`5`, `0.5`).
pub fn js_num(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `text` cut to `max_bytes` (UTF-8): its head and its tail with a marker between.
pub fn clip(text: &str, max_bytes: usize) -> String {
    let len = text.len();
    if len <= max_bytes {
        return text.to_string();
    }
    let marker = format!("\n… [{} bytes clipped] …\n", len - max_bytes);
    let available = max_bytes.saturating_sub(marker.len());
    let head_bytes = (available as f64 * 0.3).floor() as usize;
    let tail_bytes = available - head_bytes;
    let mut head_end = head_bytes;
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = len - tail_bytes;
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

pub const DEFAULT_CLIP: usize = 8_000;

/// One line for display: control characters escaped, cut to `max` characters.
pub fn one_line(text: &str, max: usize) -> String {
    let flat: String = text
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
        .chars()
        .map(|c| {
            if (c as u32) < 0x20 || c == '\u{7f}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    if flat.chars().count() > max {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    } else {
        flat
    }
}

/// A cancellation signal (a tool call cancelled by the client, or the losing
/// waits of a multi-wait). Children are cancelled with their parent.
#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelInner>);

#[derive(Default)]
struct CancelInner {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
    children: Mutex<Vec<Weak<CancelInner>>>,
}

impl CancelInner {
    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        let children = std::mem::take(&mut *self.children.lock().unwrap());
        for child in children.iter().filter_map(Weak::upgrade) {
            child.cancel();
        }
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// A signal cancelled with this one, or on its own.
    pub fn child(&self) -> Self {
        let child = Self::new();
        if self.is_cancelled() {
            child.cancel();
        } else {
            self.0
                .children
                .lock()
                .unwrap()
                .push(Arc::downgrade(&child.0));
            if self.is_cancelled() {
                child.cancel();
            }
        }
        child
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

pub async fn sleep_ms(ms: i64) {
    tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await;
}

/// Sleep `ms` unless `cancel` fires first; true when it fired.
pub async fn sleep_unless_cancelled(ms: i64, cancel: Option<&Cancel>) -> bool {
    match cancel {
        None => {
            sleep_ms(ms).await;
            false
        }
        Some(cancel) => {
            if cancel.is_cancelled() {
                return true;
            }
            tokio::select! {
                _ = sleep_ms(ms) => false,
                _ = cancel.cancelled() => true,
            }
        }
    }
}

/// A random lowercase hex string of `len` digits.
pub fn random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; len.div_ceil(2)];
    let _ = getrandom::fill(&mut bytes);
    let mut text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    text.truncate(len);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ms(Some("10m")), Some(600_000));
        assert_eq!(parse_duration_ms(Some("500ms")), Some(500));
        assert_eq!(parse_duration_ms(Some(" 2 ")), Some(2_000));
        assert_eq!(parse_duration_ms(Some("1.5H")), Some(5_400_000));
        assert_eq!(parse_duration_ms(Some("x")), None);
        assert_eq!(parse_duration_ms(Some("1.")), None);
        assert_eq!(parse_duration_ms(Some("-1s")), None);
        assert_eq!(reap_grace_ms(Some("0")), None);
        assert_eq!(reap_grace_ms(Some("off")), None);
        assert_eq!(reap_grace_ms(Some("30s")), Some(30_000));
        assert_eq!(fmt_duration(3_725_000), "1h02m");
        assert_eq!(fmt_duration(65_000), "1m05s");
        assert_eq!(fmt_duration(4_400), "4s");
    }

    #[test]
    fn text_helpers() {
        assert_eq!(shq("a/b.c"), "a/b.c");
        assert_eq!(shq("it's"), r"'it'\''s'");
        assert_eq!(js_num(5.0), "5");
        assert_eq!(js_num(0.002), "0.002");
        assert_eq!(one_line("a\nb\tc", 120), "a\\nb c");
        assert_eq!(one_line("abcdef", 4), "abc…");
        let long = "é".repeat(5000);
        let clipped = clip(&long, 1000);
        assert!(clipped.len() <= 1000 && clipped.contains("bytes clipped"));
        assert_eq!(iso_seconds(1_000), "1970-01-01T00:00:01Z");
        assert_eq!(iso_millis(1_500), "1970-01-01T00:00:01.500Z");
    }

    #[tokio::test]
    async fn cancel_children() {
        let parent = Cancel::new();
        let child = parent.child();
        assert!(!child.is_cancelled());
        parent.cancel();
        assert!(child.is_cancelled());
        assert!(sleep_unless_cancelled(10_000, Some(&child)).await);
    }
}
