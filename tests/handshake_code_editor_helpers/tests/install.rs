//! Only the exact file that a person agreed to is used, and a broken one changes nothing.
use std::path::Path;

use handshake_code_editor_helper_catalogue::{find, helper, Archive, Installed, Origin, Places, Release};
use handshake_code_editor_helper_install::*;
use sha2::{Digest, Sha256};

const PROGRAM: &str = env!("CARGO_BIN_EXE_helper_stub");

/// The program of these checks, as if it were a release of Ruff.
fn offer(version: &'static str, file: &Path) -> Offer {
    let contents = std::fs::read(file).unwrap();
    let sum: String = Sha256::digest(&contents).iter().map(|byte| format!("{byte:02x}")).collect();
    let release = Release {
        version,
        url: "https://localhost/",
        sha256: sum.leak(),
        bytes: contents.len() as u64,
        archive: Archive::None,
    };
    Offer { helper: helper("ruff").unwrap(), release }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_or_broken_file_leaves_the_installed_version_alone() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    let ruff = helper("ruff").unwrap();
    let first = install_file(offer("1", Path::new(PROGRAM)).agreed(), folder, Path::new(PROGRAM)).await.unwrap();

    let false_file = folder.join("false.exe");
    let mut contents = std::fs::read(PROGRAM).unwrap();
    *contents.last_mut().unwrap() ^= 1;
    std::fs::write(&false_file, contents).unwrap();
    let wrong = install_file(offer("2", Path::new(PROGRAM)).agreed(), folder, &false_file).await;
    assert!(matches!(wrong, Err(InstallError::WrongFile)));

    let no_program = folder.join("text.exe");
    std::fs::write(&no_program, "no program").unwrap();
    let broken = install_file(offer("2", &no_program).agreed(), folder, &no_program).await;
    assert!(matches!(broken, Err(InstallError::DoesNotWork(_))), "{broken:?}");
    assert_eq!(Installed::read(folder, ruff), Some(first));

    install_file(offer("2", Path::new(PROGRAM)).agreed(), folder, Path::new(PROGRAM)).await.unwrap();
    assert_eq!(roll_back(ruff, folder).unwrap().version, "1");
    let places = Places { helpers_folder: Some(folder.to_path_buf()), ..Places::default() };
    let found = find(ruff, &places).unwrap();
    assert_eq!(found.origin, Origin::Handshake);
    assert!(found.file.is_file());

    remove(ruff, folder).unwrap();
    assert!(find(ruff, &places).is_none());
    assert!(!found.file.exists());
}
