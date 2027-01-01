//! Starts `shell_host` on a desktop of its own, with everything it writes in one folder.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOW,
};

/// What is typed, and what a crash says. Letters only, so it can be typed.
pub const SECRET: &str = "qzxwsecretvkjq";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A folder for this run of the checks, in cargo's own place for test files.
pub fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("handshake-shell-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a folder for the checks");
        root
    })
}

/// A hidden desktop for one run, kept until the checks end. Runs at the same time must not find each other's windows.
fn desktop(number: u32) -> String {
    let name = format!("hsk_shell_checks_{}_{number}", std::process::id());
    // SAFETY: the name outlives the call; nobody switches to this desktop.
    let made = unsafe {
        CreateDesktopW(wide(&name).as_ptr(), std::ptr::null(), std::ptr::null(), 0, GENERIC_ALL, std::ptr::null())
    };
    assert!(!made.is_null(), "no hidden desktop: {}", std::io::Error::last_os_error());
    name
}

/// A process of the checks, or one it started.
pub struct Process(HANDLE);

impl Process {
    /// Its exit code, once it ended by itself within `seconds`.
    pub fn exit(&self, seconds: u32) -> Option<u32> {
        let mut code = 0;
        // SAFETY: a handle this owns.
        unsafe {
            (WaitForSingleObject(self.0, seconds * 1000) == WAIT_OBJECT_0 && GetExitCodeProcess(self.0, &mut code) != 0)
                .then_some(code)
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: a handle this owns.
        unsafe { CloseHandle(self.0) };
    }
}

pub struct Host {
    pub process: Process,
    pub id: u32,
    pub dir: PathBuf,
}

pub struct Ended {
    pub code: Option<u32>,
    pub output: String,
    pub id: u32,
    pub dir: PathBuf,
}

impl Host {
    pub fn start(run: &str, settings: &[(&str, &str)]) -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, SeqCst);
        let dir = root().join(format!("{run}-{number}"));
        std::fs::create_dir_all(dir.join("survivors")).expect("the run's folder");
        let host = Path::new(env!("CARGO_BIN_EXE_shell_host"));
        let layer = host.with_file_name("examples").join("vulkan_layer.dll");
        assert!(layer.is_file(), "{layer:?} was not built");
        let manifest = format!(
            r#"{{"file_format_version":"1.2.0","layer":{{"name":"VK_LAYER_HSK_check","type":"GLOBAL","library_path":{:?},
            "api_version":"1.3.0","implementation_version":"1","description":"counts and loses devices"}}}}"#,
            layer.display().to_string()
        );
        std::fs::write(dir.join("vulkan_layer.json"), manifest).expect("the layer's manifest");
        let text = |path: PathBuf| path.display().to_string();
        let mut pairs = vec![
            ("HSK_DIR", text(dir.clone())),
            ("HSK_TYPED", SECRET.to_owned()),
            ("HANDSHAKE_HOST_SCOPE_ID", format!("shell-checks-{}", std::process::id())),
            ("HANDSHAKE_PALMISTRY_EXE", env!("CARGO_BIN_EXE_palmistry").to_owned()),
            ("HANDSHAKE_PALMISTRY_SURVIVOR_DIR", text(dir.join("survivors"))),
            ("VK_LAYER_PATH", text(dir.clone())),
            ("VK_INSTANCE_LAYERS", "VK_LAYER_HSK_check".to_owned()),
        ];
        pairs.extend(settings.iter().map(|(name, value)| (*name, (*value).to_owned())));
        let mut line = format!("\"{}\" {run}", host.display());
        for (name, value) in pairs {
            line += &format!(" \"{name}={value}\"");
        }
        let output = File::create(dir.join("output.txt")).expect("the run's output");
        let (mut line, mut desktop) = (wide(&line), wide(&desktop(number)));
        // SAFETY: every pointer outlives the call; the handles are this process's.
        let made = unsafe {
            let handle = output.as_raw_handle();
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            let mut start: STARTUPINFOW = std::mem::zeroed();
            start.cb = size_of::<STARTUPINFOW>() as u32;
            start.lpDesktop = desktop.as_mut_ptr();
            start.dwFlags = STARTF_USESTDHANDLES;
            (start.hStdOutput, start.hStdError) = (handle, handle);
            let mut made: PROCESS_INFORMATION = std::mem::zeroed();
            let started = CreateProcessW(
                std::ptr::null(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &start,
                &mut made,
            );
            assert!(started != 0, "not started: {}", std::io::Error::last_os_error());
            CloseHandle(made.hThread);
            made
        };
        Self { process: Process(made.hProcess), id: made.dwProcessId, dir }
    }

    pub fn output(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(self.dir.join("output.txt")).unwrap_or_default()).into_owned()
    }

    /// The watcher this run started.
    pub fn watcher(&self) -> Option<Process> {
        // SAFETY: a snapshot this owns, read into a structure of the size it names.
        unsafe {
            let all = Process(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0));
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            while Process32NextW(all.0, &mut entry) != 0 {
                let name = String::from_utf16_lossy(&entry.szExeFile);
                if entry.th32ParentProcessID == self.id && name.starts_with("palmistry.exe") {
                    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
                    let opened = OpenProcess(access, 0, entry.th32ProcessID);
                    return (!opened.is_null()).then_some(Process(opened));
                }
            }
        }
        None
    }

    /// Wait until the run printed `line`, or ended.
    pub fn until(&self, line: &str) -> bool {
        let start = Instant::now();
        while !self.output().contains(line) {
            if self.process.exit(0).is_some() || start.elapsed() > Duration::from_secs(40) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// End this process the hard way, as the Task Manager does.
    pub fn kill(&self) {
        // SAFETY: the process this started.
        unsafe { TerminateProcess(self.process.0, 1) };
    }

    pub fn finish(self, seconds: u32) -> Ended {
        let code = self.process.exit(seconds);
        if code.is_none() {
            self.kill();
            self.process.exit(10);
        }
        Ended { code, output: self.output(), id: self.id, dir: self.dir.clone() }
    }
}

impl Ended {
    /// What the run itself said is wrong, or that it did not end as it should.
    pub fn problems(&self, code: u32) -> Vec<String> {
        let mut wrong: Vec<String> = self.output.lines().filter(|line| line.starts_with("FAIL")).map(str::to_owned).collect();
        let failed = !wrong.is_empty() && self.code == Some(99);
        if (self.code != Some(code) && !failed) || !self.output.contains("DONE") {
            wrong.push(format!("ended with {:?}, not {code}: {}", self.code, self.output));
        }
        wrong
    }

    /// Every file of the run: its output, the diagnostics ring, the watcher's records.
    pub fn everything_written(&self) -> Vec<(String, Vec<u8>)> {
        [self.dir.clone(), self.dir.join("survivors")]
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).expect("the run's folder").flatten())
            .filter(|entry| entry.path().is_file())
            .map(|entry| (entry.path().display().to_string(), std::fs::read(entry.path()).expect("a file of the run")))
            .collect()
    }

    /// The watcher's records, as JSON, with their file names.
    pub fn records(&self) -> Vec<(String, serde_json::Value)> {
        self.everything_written()
            .into_iter()
            .filter(|(path, _)| path.ends_with(".json") && !path.ends_with("vulkan_layer.json"))
            .filter_map(|(path, bytes)| Some((path, serde_json::from_slice(&bytes).ok()?)))
            .collect()
    }
}

/// Whether `bytes` holds `text` in either case, as UTF-8 or UTF-16.
pub fn holds(bytes: &[u8], text: &str) -> bool {
    let lower = bytes.to_ascii_lowercase();
    let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    [text.as_bytes(), &wide].iter().any(|text| lower.windows(text.len()).any(|part| part == *text))
}
