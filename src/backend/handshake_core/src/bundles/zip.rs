use std::fs::File;
use std::io::Write;
use std::path::Path;

use zip::write::FileOptions;

use crate::bundles::exporter::BundleExportError;
use crate::bundles::schemas::BundleManifest;

#[derive(Debug, Clone)]
pub struct BundleFileEntry {
    pub path: String,
    pub bytes: Vec<u8>,
    pub redacted: bool,
}

pub use crate::storage::artifacts::sha256_hex;

/// Create a deterministic ZIP archive.
pub fn write_deterministic_zip(
    output_path: &Path,
    files: &[BundleFileEntry],
) -> Result<(), BundleExportError> {
    let file = File::create(output_path)?;
    let mut writer = zip::ZipWriter::new(file);
    let timestamp = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)
        .unwrap_or_else(|_| zip::DateTime::default());
    let options = FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(6))
        .last_modified_time(timestamp);

    let mut sorted = files.to_vec();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));

    for entry in sorted {
        writer.start_file(entry.path, options)?;
        writer.write_all(&entry.bytes)?;
    }

    writer.finish()?;
    Ok(())
}

/// `bundle_hash` of a manifest (spec 10.5.6.10): the manifest without its hash and the sha256 of
/// every file it lists, in path order. The exporter and the validator both use this function.
pub fn compute_bundle_hash(manifest: &BundleManifest) -> String {
    // manifest_without_hash: set bundle_hash to empty string for hashing
    let mut manifest_clone = manifest.clone();
    manifest_clone.bundle_hash = String::new();
    let manifest_json = serde_json::to_string(&manifest_clone).unwrap_or_else(|_| "{}".to_string());

    let mut files: Vec<_> = manifest.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let hashes_joined = files
        .iter()
        .map(|file| file.sha256.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    sha256_hex(format!("{}\n{}", manifest_json, hashes_joined).as_bytes())
}
