//! Only the exact file of the list is used, a broken download goes on, a failure changes nothing, and only what Handshake
//! placed is deleted. The server of these checks runs on this computer.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{fs, thread};

use handshake_dependencies::*;
use sha2::{Digest, Sha256};

const PROGRAM: &str = env!("CARGO_BIN_EXE_stub");

/// Serves `contents`, but breaks off the first answer in the middle. The result is its address and where each request began.
fn server(contents: Vec<u8>) -> (String, Arc<Mutex<Vec<usize>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/file", listener.local_addr().unwrap().port());
    let starts = Arc::new(Mutex::new(Vec::new()));
    let starts_here = Arc::clone(&starts);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
            let mut start = 0;
            for line in lines.take_while(|line| !line.is_empty()) {
                if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    start = range.trim_end_matches('-').parse().unwrap();
                }
            }
            let first = starts_here.lock().unwrap().is_empty();
            starts_here.lock().unwrap().push(start);
            let (all, rest) = (contents.len(), &contents[start..]);
            let status = if start > 0 {
                format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{all}", all - 1)
            } else {
                "200 OK".to_owned()
            };
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", rest.len());
            stream.write_all(head.as_bytes()).unwrap();
            let _ = stream.write_all(if first { &rest[..rest.len() / 2] } else { rest });
        }
    });
    (url, starts)
}

fn sum(contents: &[u8]) -> String {
    Sha256::digest(contents).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// As if it were a version of Ruff. The person said yes to it.
fn order(version: &str, file: &str, contents: &[u8], url: String, archive: Archive, strip: usize) -> Order {
    let mut item = item("ruff").unwrap().clone();
    item.version = version.to_owned();
    item.start_check.clear();
    item.programs = vec![NamedProgram { name: "ruff".to_owned(), file: file.to_owned() }];
    item.downloads = vec![Download { url, bytes: contents.len() as u64, sha256: sum(contents), sha512: String::new(), archive, strip }];
    Order::agreed(item)
}

fn places(folder: &Path) -> Places {
    Places { folder: Some(folder.to_owned()), ..Places::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_goes_on_and_a_wrong_one_changes_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    let program = fs::read(PROGRAM).unwrap();
    let (url, starts) = server(program.clone());
    let mut first = order("1", "ruff.exe", &program, url, Archive::None, 0).item().clone();
    first.start_check = vec!["--version".to_owned()];
    install(&Order::agreed(first), folder, |_| {}).await.unwrap();
    let asked = starts.lock().unwrap().clone();
    assert!(asked.len() == 2 && asked[0] == 0 && asked[1] > 0, "{asked:?}");
    let version = || locate("ruff", &places(folder)).unwrap().version.unwrap();
    assert_eq!(version(), "1");

    // As long as the real one, with another last byte.
    let mut other = program.clone();
    *other.last_mut().unwrap() ^= 1;
    let (url, _) = server(other);
    let wrong = install(&order("2", "ruff.exe", &program, url, Archive::None, 0), folder, |_| {}).await;
    assert!(matches!(wrong, Err(InstallError::WrongFile)), "{wrong:?}");
    let parts = fs::read_dir(folder.join("ruff")).unwrap().flatten();
    assert!(parts.into_iter().all(|entry| entry.path().extension() != Some("part".as_ref())));

    let text = folder.join("text");
    fs::write(&text, "no program").unwrap();
    let mut broken = order("2", "ruff.exe", b"no program", String::new(), Archive::None, 0).item().clone();
    broken.start_check = vec!["--version".to_owned()];
    let broken = install_files(&Order::agreed(broken), folder, std::slice::from_ref(&text)).await;
    assert!(matches!(broken, Err(InstallError::DoesNotWork(_))), "{broken:?}");
    assert_eq!(version(), "1");
    assert_eq!(states(&places(folder)).iter().find(|state| state.id == "ruff").unwrap().state, State::TooOld);

    let second = order("2", "ruff.exe", b"no program", String::new(), Archive::None, 0);
    install_files(&second, folder, &[text]).await.unwrap();
    assert_eq!(version(), "2");
    assert_eq!(roll_back("ruff", folder).unwrap().version, "1");
    assert!(!to_do(folder).iter().any(|order| order.item().id == "ruff"));

    // A file of the person between ours stays, also when everything goes.
    let ours = locate("ruff", &places(folder)).unwrap().file;
    let theirs = ours.with_file_name("notes.txt");
    fs::write(&theirs, "mine").unwrap();
    fs::write(&ours, "changed").unwrap();
    assert_eq!(check("ruff", &places(folder)).unwrap().state, State::Damaged);
    assert!(remove_all(folder).is_empty());
    assert!(!ours.exists());
    assert_eq!(fs::read(theirs).unwrap(), b"mine");
}

fn tar(files: &[(&str, &str)], link: Option<(&str, &str)>) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let header = |size| {
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o644);
        header
    };
    if let Some((name, to)) = link {
        let mut header = header(0);
        header.set_entry_type(tar::EntryType::Link);
        archive.append_link(&mut header, name, to).unwrap();
    }
    for (name, text) in files {
        let mut header = header(text.len() as u64);
        // Written directly, because the library refuses a path with `..`.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        archive.append(&header, text.as_bytes()).unwrap();
    }
    archive.into_inner().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn archives_stay_in_their_folder() {
    let folder = tempfile::tempdir().unwrap();
    let plain = tar(&[("top/part/bin/ruff.exe", "program"), ("top/install.sh", "no")], Some(("top/part/bin/second.exe", "top/part/bin/ruff.exe")));
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&plain).unwrap();
    let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz2.write_all(&plain).unwrap();
    let mut xz = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
    xz.write_all(&plain).unwrap();
    let packed = [
        (Archive::TarGz, gz.finish().unwrap()),
        (Archive::TarBz2, bz2.finish().unwrap()),
        (Archive::TarXz, xz.finish().unwrap()),
    ];
    for (archive, contents) in packed {
        let file = folder.path().join("download");
        fs::write(&file, &contents).unwrap();
        let order = order(&format!("{archive:?}"), "bin/ruff.exe", &contents, String::new(), archive, 2);
        let installed = install_files(&order, folder.path(), &[file]).await.unwrap();
        let version = folder.path().join("ruff").join(installed.folder);
        assert_eq!(installed.programs["ruff"], Path::new("bin/ruff.exe"));
        assert_eq!(fs::read(version.join("bin/second.exe")).unwrap(), b"program");
        assert!(!version.join("install.sh").exists());
    }

    for name in ["../../outside.exe", "a/../../../outside.exe", "/outside.exe", "C:/outside.exe", "ruff.exe:hidden"] {
        let contents = tar(&[("ruff.exe", "program"), (name, "bad")], None);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&contents).unwrap();
        let contents = gz.finish().unwrap();
        let file = folder.path().join("download");
        fs::write(&file, &contents).unwrap();
        let order = order("bad", "ruff.exe", &contents, String::new(), Archive::TarGz, 0);
        let refused = install_files(&order, folder.path(), &[file]).await;
        assert!(matches!(refused, Err(InstallError::Unpack(_))), "{name}: {refused:?}");
    }
    assert!(!folder.path().join("outside.exe").exists());
    assert_eq!(locate("ruff", &places(folder.path())).unwrap().version.unwrap(), "TarXz");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_choice_of_the_person_comes_first_and_a_project_never() {
    let base = tempfile::tempdir().unwrap();
    let put = |name: &str| -> PathBuf {
        let file = base.path().join(name).join("ruff.exe");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, name).unwrap();
        file
    };
    let (project, computer, own) = (put("project"), put("computer"), put("own"));
    let folder = base.path().join("handshake");
    let path = std::env::join_paths([project.parent().unwrap(), computer.parent().unwrap()]).unwrap();
    let places = Places { folder: Some(folder.clone()), path: Some(path), projects: vec![base.path().join("project")] };
    let found = || locate("ruff", &places).map(|found| (found.file, found.origin)).unwrap();
    assert_eq!(found(), (computer.clone(), Origin::Computer));
    install_files(&order("1", "ruff.exe", b"own", String::new(), Archive::None, 0), &folder, &[own.clone()]).await.unwrap();
    assert_eq!(found().1, Origin::Handshake);
    choose_own("ruff", &own, &folder).unwrap();
    assert_eq!(found(), (own.clone(), Origin::Chosen));
    choose_own("ruff", &project, &folder).unwrap();
    assert_eq!(found().1, Origin::Handshake);
    remove("ruff", &folder).unwrap();
    assert_eq!(found(), (computer, Origin::Computer));
}
