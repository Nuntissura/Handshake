use chrono::{DateTime, Local, Utc};

/// When something was: "5 minutes ago", or the date and time of this computer. `at` is in milliseconds since 1970.
pub fn when(at: i64, relative: bool) -> String {
    let Some(time) = DateTime::<Utc>::from_timestamp_millis(at) else {
        return String::new();
    };
    if !relative {
        return time.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
    }
    let minutes = Utc::now().signed_duration_since(time).num_minutes();
    let (count, unit) = match minutes {
        ..=0 => return "now".to_owned(),
        1..=59 => (minutes, "minute"),
        60..=1439 => (minutes / 60, "hour"),
        1440..=43_199 => (minutes / 1440, "day"),
        43_200..=525_599 => (minutes / 43_200, "month"),
        _ => (minutes / 525_600, "year"),
    };
    let many = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{many} ago")
}
