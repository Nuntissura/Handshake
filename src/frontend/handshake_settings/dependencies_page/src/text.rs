//! The sentences of the page.

use handshake_dependencies::{InstallError, Item};

/// As the makers of downloads count: 1 MB is 1,000,000 bytes.
pub(crate) fn size(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} bytes"),
        1_000..=999_999 => format!("{} kB", bytes / 1_000),
        1_000_000..=999_999_999 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

/// Where its downloads come from.
pub(crate) fn makers(item: &Item) -> String {
    let mut hosts: Vec<&str> = Vec::new();
    for download in &item.downloads {
        let host = download.url.split('/').nth(2).unwrap_or(&download.url);
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts.join(", ")
}

pub(crate) const NO_CHECKSUM: &str = "Its maker gives no fixed checksum, so Handshake cannot tell whether a download is the \
    right file and does not fetch it. Install it yourself, and Handshake finds it, or choose the file here.";

/// Why it did not work, and what the person can do. `kept`: how much of the download is here.
pub(crate) fn failure(item: &Item, error: &InstallError, kept: u64) -> String {
    let go_on = if kept > 0 {
        format!("The {} that came so far are kept; press Continue to go on.", size(kept))
    } else {
        "Press the button to try again.".to_owned()
    };
    match error {
        InstallError::Unreachable(_) => {
            format!("There is no internet connection, or {} cannot be reached. {go_on}", makers(item))
        }
        InstallError::Download(why) => format!("The download stopped: {why}. {go_on}"),
        InstallError::NoChecksum => NO_CHECKSUM.to_owned(),
        InstallError::WrongFile => {
            "What came is not the file that the list names. It was deleted, and nothing of it ran.".to_owned()
        }
        InstallError::InUse => "It still runs, so not all of it could be deleted. Close what uses it and try again.".to_owned(),
        other => format!("It did not work: {other}."),
    }
}

/// What the person agrees to before a download.
pub(crate) fn agree(items: &[&Item]) -> String {
    let all: u64 = items.iter().map(|item| item.bytes()).sum();
    let mut text = format!("Download {} in total?", size(all));
    for item in items {
        let Item { name, version, licence, .. } = item;
        text.push_str(&format!("\n{name} {version}, {}, from {}, licence {licence}", size(item.bytes()), makers(item)));
    }
    text
}
