use std::path::Path;
use std::time::{Duration, SystemTime};

/// `new Date().toISOString()`: millisecond precision, `Z` suffix.
pub fn iso_now() -> String {
    iso(chrono::Utc::now())
}

pub fn iso(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// e.g. "12/18/2026, 10:57:24 AM PST" (the format server.js wrote).
pub fn pst_timestamp() -> String {
    let t = chrono::Utc::now().with_timezone(&chrono_tz::America::Los_Angeles);
    format!("{} PST", t.format("%m/%d/%Y, %-I:%M:%S %p"))
}

/// "60s", "5m", "1h" or a bare number of seconds.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let (num, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&s[..i], &s[i..]),
        None => (s, "s"),
    };
    let v: u64 = num.parse().ok()?;
    match unit {
        "s" => Some(Duration::from_secs(v)),
        "m" => Some(Duration::from_secs(v * 60)),
        "h" => Some(Duration::from_secs(v * 3600)),
        _ => None,
    }
}

pub fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

/// Delete files older than `max_age` in each subdirectory of `root`.
pub fn cleanup_old_files(root: &Path, max_age: Duration) {
    let Ok(dirs) = std::fs::read_dir(root) else { return };
    let now = SystemTime::now();
    let mut deleted = 0;
    for d in dirs.flatten() {
        if !d.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(d.path()) else { continue };
        for f in files.flatten() {
            let old = f
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > max_age);
            if old && std::fs::remove_file(f.path()).is_ok() {
                deleted += 1;
            }
        }
    }
    if deleted > 0 {
        crate::info!(format!("Cleaned up {deleted} files older than {} days", max_age.as_secs() / 86400));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    #[test]
    fn durations() {
        assert_eq!(super::parse_duration("60s"), Some(Duration::from_secs(60)));
        assert_eq!(super::parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(super::parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(super::parse_duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(super::parse_duration("x"), None);
    }
}
