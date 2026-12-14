//! End-to-end tests of `lighter_shell_ext.dll` as Explorer uses it: COM activation through the
//! per-user registry, the command's metadata, `Invoke` over the IPC pipe and through the
//! `lighter.exe --from-list` fallback, the classic context menu, and the install API.
//!
//! Custom harness: when started as `lighter.exe --from-list <file> --mode <mode>` this binary is
//! the stub the fallback launches, recording what it received. Everything runs against the test
//! CLSID and the `lighter-ipc-shelltest-{sid}` pipe, so a developer's real Lighter is untouched,
//! and every registration and file is removed again.

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    {
        imp::main()
    }
    #[cfg(not(windows))]
    {
        println!("explorer_command: Windows only, nothing to run");
        ExitCode::SUCCESS
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use lighter_shell_ext::manifest::{PACKAGE_FILE_NAME, PackageVersion};
    use lighter_shell_ext::protocol::{INLINE_LIMIT_BYTES, inline_message_len};
    use lighter_shell_ext::{
        InstallOptions, LegacyMenu, LegacyMenuStatus, MenuSurface, Scope, SdkTools, SparseManifest, TEST_CLSID_BRACED,
        UninstallOptions, package, register_legacy_menu, unregister_legacy_menu,
    };
    use serde_json::Value;
    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, ERROR_PIPE_CONNECTED, FreeLibrary, HANDLE, HINSTANCE, HLOCAL, HWND, LPARAM,
        LocalFree, S_FALSE, S_OK, WPARAM,
    };
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, GetFileVersionInfoSizeW, GetFileVersionInfoW, PIPE_ACCESS_DUPLEX, VerQueryValueW,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, IClassFactory,
    };
    use windows::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW,
    };
    use windows::Win32::System::Ole::IObjectWithSite;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_ENABLED,
        ECS_HIDDEN, GCS_VERBW, IContextMenu, IContextMenu3, IEnumExplorerCommand, IExplorerCommand, ILFindLastID,
        ILFree, IShellFolder, IShellItem, IShellItemArray, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_UNICODE,
        SHBindToParent, SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists,
        SHCreateShellItemArrayFromShellItem, SHParseDisplayName, SHSimpleIDListFromPath,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyIcon, DestroyMenu, GetMenuItemCount, GetMenuItemID, GetMenuStringW, GetSubMenu, HICON,
        HMENU, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_BYCOMMAND, MF_BYPOSITION, SW_SHOWNORMAL, WM_INITMENUPOPUP,
    };
    use windows_core::{GUID, HRESULT, IUnknown, Interface, PCSTR, PCWSTR, PSTR, PWSTR};

    const TEST_CLSID: GUID = GUID::from_u128(0x6B9B7B00_4C19_4E5A_9F1D_1A9E0F4C1AFE);
    /// The class `shell install` registers (lighter_shell_ext::CLSID).
    const INSTALLED_CLSID: GUID = GUID::from_u128(0x6B9B7B00_4C19_4E5A_9F1D_1A9E0F4C1A11);
    const TEST_VERB: &str = "LighterShellTest";
    const TEST_TITLE: &str = "Make Lighter (shell test)";
    const DLL_NAME: &str = "lighter_shell_ext.dll";
    const STUB_TIMEOUT: Duration = Duration::from_secs(20);

    type TestResult = Result<(), String>;

    macro_rules! ensure {
        ($cond:expr, $($fmt:tt)+) => {
            if !$cond {
                return Err(format!($($fmt)+));
            }
        };
    }

    fn os(what: &str) -> impl FnOnce(windows_core::Error) -> String + '_ {
        move |e| format!("{what}: {e}")
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Takes ownership of a COM out-string.
    fn take(text: PWSTR) -> String {
        // SAFETY: COM out-strings are NUL-terminated CoTaskMemAlloc buffers owned by the caller.
        let value = unsafe { text.to_string() }.unwrap_or_default();
        // SAFETY: as above; freed exactly once.
        unsafe { CoTaskMemFree(Some(text.0 as *const _)) };
        value
    }

    // ---------------------------------------------------------------------------------------
    // Stub lighter.exe

    fn record_stub(args: &[OsString]) -> ExitCode {
        let Ok(exe) = std::env::current_exe() else { return ExitCode::FAILURE };
        let Some(dir) = exe.parent() else { return ExitCode::FAILURE };
        let list_lines = args.get(2).and_then(|p| fs::read_to_string(p).ok()).map(|t| t.lines().count());
        let record = serde_json::json!({
            "pid": std::process::id(),
            "args": args.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "cwd": std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
            "list_lines": list_lines,
        });
        let pid = std::process::id();
        let partial = dir.join(format!("stub-{pid}.partial"));
        let done = dir.join(format!("stub-{pid}.record"));
        if fs::write(&partial, record.to_string()).and_then(|()| fs::rename(&partial, &done)).is_err() {
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    // ---------------------------------------------------------------------------------------
    // Environment

    struct Env {
        root: PathBuf,
        install: PathBuf,
        work: PathBuf,
        temp: PathBuf,
        dll: PathBuf,
        pipe: String,
        /// 5,000 real files, created and parsed once and shared by the tests that need them.
        files_5000: std::cell::OnceCell<(Vec<PathBuf>, Pidls)>,
    }

    fn strip_verbatim(path: PathBuf) -> PathBuf {
        match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
            Some(plain) if !plain.starts_with("UNC\\") => PathBuf::from(plain),
            _ => path,
        }
    }

    fn user_sid() -> Result<String, String> {
        let mut token = HANDLE::default();
        // SAFETY: pseudo handle of this process; valid out pointer.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(os("OpenProcessToken"))?;
        let mut buffer = vec![0u64; 64];
        let mut needed = 0;
        // SAFETY: buffer of 512 aligned bytes, enough for TOKEN_USER with any SID.
        unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), 512, &mut needed) }
            .map_err(os("GetTokenInformation"))?;
        // SAFETY: token handle owned here.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(token) };
        // SAFETY: filled by GetTokenInformation(TokenUser).
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut text = PWSTR::null();
        // SAFETY: valid SID; output freed with LocalFree.
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }.map_err(os("ConvertSidToStringSidW"))?;
        // SAFETY: valid NUL-terminated string from the call above.
        let sid = unsafe { text.to_string() }.map_err(|e| e.to_string())?;
        // SAFETY: LocalAlloc'd by ConvertSidToStringSidW.
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        Ok(sid)
    }

    impl Env {
        fn setup() -> Result<Env, String> {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_dir = exe.parent().ok_or("test executable has no directory")?;
            let built = [exe_dir.join(DLL_NAME), exe_dir.join("..").join(DLL_NAME)]
                .into_iter()
                .find(|p| p.is_file())
                .ok_or_else(|| format!("{DLL_NAME} was not built next to {}", exe.display()))?;
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!("lighter-shell-test-{}-{nanos:x}", std::process::id()));
            fs::create_dir_all(&root).map_err(|e| format!("creating {}: {e}", root.display()))?;
            let root = strip_verbatim(fs::canonicalize(&root).map_err(|e| e.to_string())?);
            let env = Env {
                install: root.join("install"),
                work: root.join("work"),
                temp: root.join("tmp"),
                dll: root.join("install").join(DLL_NAME),
                pipe: format!(r"\\.\pipe\lighter-ipc-shelltest-{}", user_sid()?),
                root,
                files_5000: std::cell::OnceCell::new(),
            };
            for dir in [&env.install, &env.work, &env.temp] {
                fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
            }
            fs::copy(&built, &env.dll).map_err(|e| format!("copying the DLL: {e}"))?;
            fs::copy(&exe, env.install.join("lighter.exe")).map_err(|e| format!("copying the stub: {e}"))?;
            // List files go to %TEMP%; keep them inside the test tree. Single-threaded here.
            // SAFETY: no other thread exists yet that could read the environment concurrently.
            unsafe {
                // Activation through the installed class reads the user's configuration
                // by default. Use the fixture's settings even when the user enables a submenu.
                std::env::set_var("LIGHTER_CONFIG_DIR", &env.install);
                std::env::set_var("TMP", &env.temp);
                std::env::set_var("TEMP", &env.temp);
            }
            // Leftovers of an aborted earlier run would make results ambiguous.
            unregister_legacy_menu(TEST_VERB, TEST_CLSID_BRACED).map_err(|e| e.to_string())?;
            register_legacy_menu(&LegacyMenu {
                verb: TEST_VERB,
                clsid: TEST_CLSID_BRACED,
                dll: &env.dll,
                title: TEST_TITLE,
            })
            .map_err(|e| format!("registering the test class: {e}"))?;
            unsafe {
                windows::Win32::UI::Shell::SHChangeNotify(
                    windows::Win32::UI::Shell::SHCNE_ASSOCCHANGED,
                    windows::Win32::UI::Shell::SHCNF_IDLIST,
                    None,
                    None,
                );
            }
            Ok(env)
        }

        fn files_5000(&self) -> Result<&(Vec<PathBuf>, Pidls), String> {
            if let Some(files) = self.files_5000.get() {
                return Ok(files);
            }
            let files = create_files(&self.work.join("five-thousand"), 5_000, "selected")?;
            let pidls = Pidls::parse(&files)?;
            Ok(self.files_5000.get_or_init(|| (files, pidls)))
        }

        fn config(&self, text: Option<&str>) -> TestResult {
            let path = self.install.join("config.toml");
            match text {
                Some(text) => fs::write(&path, text).map_err(|e| e.to_string()),
                None => match fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(()),
                },
            }
        }

        fn list_files(&self) -> Vec<PathBuf> {
            fs::read_dir(&self.temp)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("lighter-batch-") && n.ends_with(".list"))
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        fn stub_records(&self) -> Vec<PathBuf> {
            fs::read_dir(&self.install)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "record"))
                        .collect()
                })
                .unwrap_or_default()
        }

        /// Waits for the stub to report, waits for it to exit, and consumes the record.
        fn wait_for_stub(&self) -> Result<Value, String> {
            let deadline = Instant::now() + STUB_TIMEOUT;
            loop {
                if let Some(path) = self.stub_records().into_iter().next() {
                    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    let record: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                    if let Some(pid) = record["pid"].as_u64() {
                        // SAFETY: synchronize-only handle to wait for the stub's exit.
                        if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid as u32) } {
                            // SAFETY: valid process handle, closed right after.
                            unsafe {
                                WaitForSingleObject(process, 10_000);
                                let _ = windows::Win32::Foundation::CloseHandle(process);
                            }
                        }
                    }
                    fs::remove_file(&path).map_err(|e| e.to_string())?;
                    return Ok(record);
                }
                if Instant::now() > deadline {
                    return Err("lighter.exe (stub) was not started".to_owned());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        fn clean_lists(&self) {
            for list in self.list_files() {
                let _ = fs::remove_file(list);
            }
        }

        fn teardown(self) -> Vec<String> {
            let mut problems = Vec::new();
            if let Err(e) = unregister_legacy_menu(TEST_VERB, TEST_CLSID_BRACED) {
                problems.push(format!("unregistering the test class: {e}"));
            }
            let status = LegacyMenuStatus::read(TEST_VERB, TEST_CLSID_BRACED);
            if !status.is_empty() {
                problems.push(format!("test registration left behind: {status:?}"));
            }
            // SAFETY: balances CoInitializeEx in `main`; releases the in-process server so its
            // file can be deleted.
            unsafe { CoUninitialize() };
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match fs::remove_dir_all(&self.root) {
                    Ok(()) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) if Instant::now() > deadline => {
                        problems.push(format!("could not remove {}: {e}", self.root.display()));
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
            problems
        }
    }

    // ---------------------------------------------------------------------------------------
    // Shell items

    struct Pidls(Vec<*mut ITEMIDLIST>);

    impl Drop for Pidls {
        fn drop(&mut self) {
            for &pidl in &self.0 {
                // SAFETY: each PIDL was allocated by the shell and is freed once.
                unsafe { ILFree(Some(pidl)) };
            }
        }
    }

    impl Pidls {
        /// PIDLs of existing files and folders.
        fn parse(paths: &[PathBuf]) -> Result<Pidls, String> {
            let mut pidls = Pidls(Vec::with_capacity(paths.len()));
            for path in paths {
                let mut pidl = std::ptr::null_mut();
                let name = wide_path(path);
                // SAFETY: NUL-terminated name and valid out pointer.
                unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut pidl, 0, None) }
                    .map_err(|e| format!("parsing {}: {e}", path.display()))?;
                pidls.0.push(pidl);
            }
            Ok(pidls)
        }

        /// Simple PIDLs, which need not exist on disk: cheap enough for six-figure selections.
        fn simple(paths: &[String]) -> Result<Pidls, String> {
            let mut pidls = Pidls(Vec::with_capacity(paths.len()));
            for path in paths {
                let name = wide(path);
                // SAFETY: NUL-terminated path.
                let pidl = unsafe { SHSimpleIDListFromPath(PCWSTR(name.as_ptr())) };
                ensure!(!pidl.is_null(), "SHSimpleIDListFromPath({path}) failed");
                pidls.0.push(pidl);
            }
            Ok(pidls)
        }

        fn array(&self) -> Result<IShellItemArray, String> {
            let list: Vec<*const ITEMIDLIST> = self.0.iter().map(|&p| p as *const _).collect();
            // SAFETY: every entry is a valid absolute PIDL that outlives the call.
            unsafe { SHCreateShellItemArrayFromIDLists(&list) }.map_err(os("SHCreateShellItemArrayFromIDLists"))
        }
    }

    fn create_files(dir: &Path, count: usize, prefix: &str) -> Result<Vec<PathBuf>, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        (0..count)
            .map(|i| {
                let path = dir.join(format!("{prefix} {i:05} \u{00E9}t\u{00E9} \u{1F4F7}.JpG"));
                fs::write(&path, b"x").map_err(|e| format!("creating {}: {e}", path.display()))?;
                Ok(path)
            })
            .collect()
    }

    fn strings(paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| p.to_string_lossy().into_owned()).collect()
    }

    fn control_panel() -> Result<IShellItem, String> {
        let name = wide("::{26EE0668-A00A-44D7-9371-BEB064C98683}");
        // SAFETY: NUL-terminated parsing name.
        unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }.map_err(os("Control Panel item"))
    }

    // ---------------------------------------------------------------------------------------
    // Test pipe server

    #[derive(Clone, Copy)]
    enum Answer {
        Ack,
        Refuse,
        Silent,
    }

    struct Server {
        name: String,
        messages: mpsc::Receiver<Vec<Value>>,
    }

    impl Server {
        fn start(name: &str, answer: Answer) -> Result<Server, String> {
            let wide_name = wide(name);
            // SAFETY: NUL-terminated name; default security (current user and admins).
            let handle = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wide_name.as_ptr()),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    1 << 16,
                    1 << 16,
                    0,
                    None,
                )
            };
            ensure!(!handle.is_invalid(), "CreateNamedPipeW({name}): {}", windows_core::Error::from_thread());
            let raw = handle.0 as usize;
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let handle = HANDLE(raw as *mut _);
                // SAFETY: the pipe handle is valid and owned by this thread from here on.
                let connected = unsafe { ConnectNamedPipe(handle, None) };
                // SAFETY: transfers ownership of the synchronous pipe handle to `File`.
                let mut pipe = unsafe { fs::File::from_raw_handle(handle.0) };
                let mut messages = Vec::new();
                if connected.is_ok() || connected.is_err_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult()) {
                    loop {
                        let mut header = [0u8; 4];
                        if pipe.read_exact(&mut header).is_err() {
                            break;
                        }
                        let mut body = vec![0u8; u32::from_le_bytes(header) as usize];
                        if pipe.read_exact(&mut body).is_err() {
                            break;
                        }
                        let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let count = message["paths"].as_array().map_or(0, Vec::len);
                        messages.push(message);
                        let reply = match answer {
                            Answer::Ack => format!(r#"{{"v":1,"type":"ack","accepted":{count}}}"#),
                            Answer::Refuse => r#"{"v":1,"type":"error","message":"shutting down"}"#.to_owned(),
                            Answer::Silent => continue,
                        };
                        let mut frame = (reply.len() as u32).to_le_bytes().to_vec();
                        frame.extend_from_slice(reply.as_bytes());
                        if pipe.write_all(&frame).is_err() {
                            break;
                        }
                    }
                }
                // Close the instance before reporting, so the next test can create the pipe again.
                drop(pipe);
                let _ = tx.send(messages);
            });
            Ok(Server { name: name.to_owned(), messages: rx })
        }

        /// The messages received. A server nobody connected to is released by connecting once.
        fn finish(self, wait: Duration) -> Vec<Value> {
            if let Ok(messages) = self.messages.recv_timeout(wait) {
                return messages;
            }
            drop(fs::OpenOptions::new().read(true).write(true).open(&self.name));
            self.messages.recv_timeout(Duration::from_secs(10)).unwrap_or_default()
        }
    }

    fn paths_of(message: &Value) -> Vec<String> {
        message["paths"]
            .as_array()
            .map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    }

    // ---------------------------------------------------------------------------------------
    // COM helpers

    fn command() -> Result<IExplorerCommand, String> {
        // SAFETY: plain activation of the registered test class.
        unsafe { CoCreateInstance(&TEST_CLSID, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }
            .map_err(os("CoCreateInstance"))
    }

    fn sub_commands(command: &IExplorerCommand) -> Result<Vec<IExplorerCommand>, String> {
        // SAFETY: plain COM calls.
        let entries = unsafe { command.EnumSubCommands() }.map_err(os("EnumSubCommands"))?;
        let mut slots: [Option<IExplorerCommand>; 8] = Default::default();
        let mut fetched = 0u32;
        // SAFETY: eight writable slots; `fetched` receives the count.
        let hr = unsafe { entries.Next(&mut slots, Some(&mut fetched)) };
        ensure!(hr == S_FALSE, "Next(8) over 3 entries returned {hr:?}, expected S_FALSE");
        Ok(slots.into_iter().take(fetched as usize).flatten().collect())
    }

    fn title(command: &IExplorerCommand) -> Result<String, String> {
        // SAFETY: plain COM call; the returned string is owned by us.
        unsafe { command.GetTitle(None::<&IShellItemArray>) }.map(take).map_err(os("GetTitle"))
    }

    fn invoke(command: &IExplorerCommand, items: &IShellItemArray) -> Result<Duration, String> {
        let start = Instant::now();
        // SAFETY: plain COM call with a live item array.
        unsafe { command.Invoke(items, None::<&windows::Win32::System::Com::IBindCtx>) }.map_err(os("Invoke"))?;
        Ok(start.elapsed())
    }

    // ---------------------------------------------------------------------------------------
    // Tests

    fn dll_resources_and_exports(env: &Env) -> TestResult {
        let path = wide_path(&env.dll);
        // SAFETY: loads the DLL as a resource-only image; no code runs.
        let module = unsafe {
            LoadLibraryExW(PCWSTR(path.as_ptr()), None, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE)
        }
        .map_err(os("LoadLibraryExW"))?;
        let mut result = Ok(());
        'icons: for id in [lighter_shell_ext::ICON_LIGHT_INK, lighter_shell_ext::ICON_DARK_INK] {
            for size in [16, 20, 24, 32, 40, 48] {
                // SAFETY: integer resource id passed as MAKEINTRESOURCE.
                let icon = unsafe {
                    LoadImageW(
                        Some(HINSTANCE(module.0)),
                        PCWSTR(id as usize as *const u16),
                        IMAGE_ICON,
                        size,
                        size,
                        LR_DEFAULTCOLOR,
                    )
                };
                match icon {
                    // SAFETY: icon handle created by LoadImageW.
                    Ok(icon) => unsafe {
                        let _ = DestroyIcon(HICON(icon.0));
                    },
                    Err(e) => {
                        result = Err(format!("icon {id} at {size}px: {e}"));
                        break 'icons;
                    }
                }
            }
        }
        // SAFETY: module loaded above.
        let _ = unsafe { FreeLibrary(module) };
        result?;

        let mut ignored = 0;
        // SAFETY: NUL-terminated path.
        let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), Some(&mut ignored)) };
        ensure!(size > 0, "no version resource");
        let mut block = vec![0u8; size as usize];
        // SAFETY: `block` has `size` bytes.
        unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, block.as_mut_ptr().cast()) }
            .map_err(os("GetFileVersionInfoW"))?;
        let query = |key: &str| -> Option<String> {
            let key = wide(key);
            let mut value = std::ptr::null_mut();
            let mut len = 0u32;
            // SAFETY: `block` holds a version resource; VerQueryValueW points into it.
            let found = unsafe { VerQueryValueW(block.as_ptr().cast(), PCWSTR(key.as_ptr()), &mut value, &mut len) };
            if !found.as_bool() || value.is_null() || len == 0 {
                return None;
            }
            // SAFETY: `len` UTF-16 units (including NUL) inside `block`.
            let units = unsafe { std::slice::from_raw_parts(value as *const u16, len as usize) };
            Some(String::from_utf16_lossy(units).trim_end_matches('\0').to_owned())
        };
        ensure!(query(r"\StringFileInfo\040904B0\ProductName").as_deref() == Some("Lighter"), "ProductName missing");
        let version = query(r"\StringFileInfo\040904B0\FileVersion").unwrap_or_default();
        ensure!(version.parse::<PackageVersion>().is_ok(), "FileVersion {version:?} is not a version");

        // Loaded as code through COM, the four server exports resolve and behave.
        let command = command()?;
        // SAFETY: NUL-terminated path of a module this process has loaded.
        let module = unsafe { GetModuleHandleW(PCWSTR(path.as_ptr())) }.map_err(os("GetModuleHandleW"))?;
        for name in ["DllGetClassObject", "DllCanUnloadNow", "DllRegisterServer", "DllUnregisterServer"] {
            let name_z = format!("{name}\0");
            // SAFETY: NUL-terminated ASCII export name.
            let proc = unsafe { GetProcAddress(module, PCSTR(name_z.as_ptr())) };
            ensure!(proc.is_some(), "{name} is not exported");
        }
        // SAFETY: exported with this exact signature.
        let can_unload: extern "system" fn() -> HRESULT = unsafe {
            std::mem::transmute(
                GetProcAddress(module, PCSTR(c"DllCanUnloadNow".as_ptr().cast())).ok_or("DllCanUnloadNow")?,
            )
        };
        type GetClassObject =
            unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut std::ffi::c_void) -> HRESULT;
        // SAFETY: exported with this exact signature.
        let get_class_object: GetClassObject = unsafe {
            std::mem::transmute(
                GetProcAddress(module, PCSTR(c"DllGetClassObject".as_ptr().cast())).ok_or("DllGetClassObject")?,
            )
        };
        ensure!(can_unload() == S_FALSE, "DllCanUnloadNow must refuse while a command is alive");
        drop(command);
        ensure!(can_unload() == S_OK, "DllCanUnloadNow must allow unloading once every object is released");
        let mut out = std::ptr::null_mut();
        let unknown = GUID::from_u128(0x0123_4567_89AB_CDEF_0123_4567_89AB_CDEF);
        // SAFETY: valid GUID pointers and out pointer.
        let hr = unsafe { get_class_object(&unknown, &IClassFactory::IID, &mut out) };
        ensure!(hr == CLASS_E_CLASSNOTAVAILABLE && out.is_null(), "unknown CLSID gave {hr:?}");
        Ok(())
    }

    fn metadata_single_command(env: &Env) -> TestResult {
        env.config(None)?;
        let command = command()?;
        ensure!(title(&command)? == "Make Lighter", "title");
        // SAFETY: plain COM calls.
        unsafe {
            ensure!(command.GetFlags().map_err(os("GetFlags"))? == ECF_DEFAULT.0 as u32, "flags without submenu");
            ensure!(command.EnumSubCommands().is_err(), "no sub-commands without the submenu setting");
            ensure!(command.GetToolTip(None::<&IShellItemArray>).is_err(), "no tooltip");
            ensure!(command.GetCanonicalName().map_err(os("GetCanonicalName"))? != GUID::zeroed(), "canonical name");
            ensure!(
                command.GetState(None::<&IShellItemArray>, false).map_err(os("GetState"))? == ECS_ENABLED.0 as u32,
                "enabled before Explorer has a selection"
            );
            let icon = take(command.GetIcon(None::<&IShellItemArray>).map_err(os("GetIcon"))?);
            let (file, id) = icon.rsplit_once(',').ok_or(format!("icon location {icon:?}"))?;
            ensure!(Path::new(file) == env.dll, "icon file {file} is not the DLL");
            ensure!(["-101", "-102"].contains(&id), "icon id {id}");
        }

        let site = command.cast::<IObjectWithSite>().map_err(os("IObjectWithSite"))?;
        let some_site: IUnknown = control_panel()?.cast().map_err(os("IUnknown"))?;
        // SAFETY: plain COM calls.
        unsafe {
            ensure!(site.GetSite::<IUnknown>().is_err(), "no site before SetSite");
            site.SetSite(&some_site).map_err(os("SetSite"))?;
            let back: IUnknown = site.GetSite().map_err(os("GetSite"))?;
            ensure!(back == some_site, "GetSite returns the site");
            site.SetSite(None::<&IUnknown>).map_err(os("SetSite(null)"))?;
            ensure!(site.GetSite::<IUnknown>().is_err(), "site cleared");
        }
        Ok(())
    }

    fn metadata_submenu(env: &Env) -> TestResult {
        env.config(Some("# shell test\n[shell]\nsubmenu = true\nmode = \"slab\"\n"))?;
        let result = (|| {
            let command = command()?;
            ensure!(title(&command)? == "Lighter", "submenu parent title");
            // SAFETY: plain COM call.
            let flags = unsafe { command.GetFlags() }.map_err(os("GetFlags"))?;
            ensure!(flags == ECF_HASSUBCOMMANDS.0 as u32, "flags {flags:#x}");
            let entries = sub_commands(&command)?;
            let titles: Vec<String> = entries.iter().map(title).collect::<Result<_, _>>()?;
            ensure!(
                titles == ["Make Lighter", "Make Lighter (Aggressive)", "Open in Lighter\u{2026}"],
                "entries {titles:?}"
            );
            for entry in &entries {
                // SAFETY: plain COM calls.
                unsafe {
                    ensure!(entry.GetFlags().map_err(os("GetFlags"))? == ECF_DEFAULT.0 as u32, "entry flags");
                    ensure!(entry.GetIcon(None::<&IShellItemArray>).is_err(), "entries are text-only");
                }
            }
            let mut names: Vec<u128> = entries
                .iter()
                // SAFETY: plain COM call.
                .map(|e| unsafe { e.GetCanonicalName() }.map(|g| g.to_u128()).map_err(os("GetCanonicalName")))
                .collect::<Result<_, _>>()?;
            names.sort_unstable();
            names.dedup();
            ensure!(names.len() == 3, "entries need distinct canonical names");

            // SAFETY: plain COM calls on the enumerator.
            unsafe {
                let enumerator: IEnumExplorerCommand = command.EnumSubCommands().map_err(os("EnumSubCommands"))?;
                enumerator.Skip(1).map_err(os("Skip"))?;
                let mut one: [Option<IExplorerCommand>; 1] = Default::default();
                ensure!(enumerator.Next(&mut one, None) == S_OK, "Next(1) after Skip(1)");
                let second = one[0].take().ok_or("Next(1) returned nothing")?;
                ensure!(title(&second)? == "Make Lighter (Aggressive)", "Skip moves the cursor");
                let clone = enumerator.Clone().map_err(os("Clone"))?;
                let mut rest: [Option<IExplorerCommand>; 4] = Default::default();
                let mut fetched = 0;
                ensure!(clone.Next(&mut rest, Some(&mut fetched)) == S_FALSE && fetched == 1, "clone keeps the cursor");
                // Skipping past the end (S_FALSE, a success code) leaves nothing to fetch.
                let _ = enumerator.Skip(5);
                let mut none: [Option<IExplorerCommand>; 1] = Default::default();
                let mut fetched_none = 7;
                ensure!(
                    enumerator.Next(&mut none, Some(&mut fetched_none)) == S_FALSE && fetched_none == 0,
                    "Next at the end"
                );
                enumerator.Reset().map_err(os("Reset"))?;
                let mut first: [Option<IExplorerCommand>; 1] = Default::default();
                ensure!(enumerator.Next(&mut first, None) == S_OK, "Next after Reset");
                ensure!(title(first[0].as_ref().ok_or("no entry")?)? == "Make Lighter", "Reset rewinds");
            }

            // Turning the setting off again is picked up without reloading the DLL.
            env.config(Some("[shell]\nsubmenu = false\nvideo_action = \"gif\"\n"))?;
            ensure!(title(&command)? == "Make Lighter", "setting change seen live");

            // Per-type action changes the menu title for matching single-group selections.
            let mp4 = env.work.join("sample.mp4");
            let png = env.work.join("sample.png");
            fs::write(&mp4, b"x").map_err(|e| e.to_string())?;
            fs::write(&png, b"x").map_err(|e| e.to_string())?;
            let mp4_array = Pidls::parse(std::slice::from_ref(&mp4))?.array()?;
            let mixed_array = Pidls::parse(&[mp4, png])?.array()?;
            // SAFETY: plain COM call on a live array.
            let video_title = unsafe { command.GetTitle(&mp4_array) }.map(take).map_err(os("GetTitle"))?;
            ensure!(video_title == "Compress to GIF", "video action title: {video_title}");
            // SAFETY: plain COM call on a live array.
            let mixed_title = unsafe { command.GetTitle(&mixed_array) }.map(take).map_err(os("GetTitle"))?;
            ensure!(mixed_title == "Make Lighter", "mixed fallback title: {mixed_title}");
            Ok(())
        })();
        env.config(None)?;
        result
    }

    fn state_follows_selection(env: &Env) -> TestResult {
        let files = create_files(&env.work.join("state"), 2, "state")?;
        let pidls = Pidls::parse(&files)?;
        let files_array = pidls.array()?;
        let text = env.work.join("notes.TxT");
        fs::write(&text, b"hello").map_err(|e| e.to_string())?;
        let text_array = Pidls::parse(&[text])?.array()?;
        let unsupported = ["notes.txt.bak", "picture.jpg.exe", "README"].map(|name| env.work.join(name));
        for path in &unsupported {
            fs::write(path, b"x").map_err(|e| e.to_string())?;
        }
        let unsupported_array = Pidls::parse(&unsupported)?.array()?;
        let mixed_array = Pidls::parse(&[unsupported[0].clone(), files[0].clone()])?.array()?;
        let mut large = vec![unsupported[0].clone(); 64];
        let large_unsupported = Pidls::parse(&large)?.array()?;
        large.push(files[0].clone());
        let late_match = Pidls::parse(&large)?.array()?;
        // SAFETY: plain shell call.
        let panel_array: IShellItemArray =
            unsafe { SHCreateShellItemArrayFromShellItem(&control_panel()?) }.map_err(os("item array"))?;
        let folder_pidls = Pidls::parse(std::slice::from_ref(&env.work))?;
        let command = command()?;
        // SAFETY: plain COM calls.
        unsafe {
            ensure!(command.GetState(&files_array, false).map_err(os("GetState"))? == ECS_ENABLED.0 as u32, "files");
            ensure!(command.GetState(&text_array, false).map_err(os("GetState"))? == ECS_ENABLED.0 as u32, "text");
            let title = command.GetTitle(&text_array).map(take).map_err(os("GetTitle"))?;
            ensure!(title == "Open in Lighter\u{2026}", "TXT opens the converter");
            ensure!(
                command.GetState(&unsupported_array, false).map_err(os("GetState"))? == ECS_HIDDEN.0 as u32,
                "an unsupported-only selection hides the command"
            );
            ensure!(
                command.GetState(&mixed_array, false).map_err(os("GetState"))? == ECS_ENABLED.0 as u32,
                "a compatible second item keeps the command visible"
            );
            ensure!(
                command.GetState(&late_match, false).is_err_and(|e| e.code().0 as u32 == 0x8000_000A),
                "defer a long selection via E_PENDING"
            );
            ensure!(
                command.GetState(&late_match, true).map_err(os("GetState"))? == ECS_ENABLED.0 as u32,
                "a late match keeps the command visible"
            );
            ensure!(
                command.GetState(&large_unsupported, true).map_err(os("GetState"))? == ECS_HIDDEN.0 as u32,
                "large selections of unsupported items hide the command"
            );
            ensure!(
                command.GetState(&folder_pidls.array()?, false).map_err(os("GetState"))? == ECS_ENABLED.0 as u32,
                "folders"
            );
            ensure!(
                command.GetState(&panel_array, false).map_err(os("GetState"))? == ECS_HIDDEN.0 as u32,
                "virtual items hide the command"
            );
        }
        Ok(())
    }

    fn text_only_opens_the_app(env: &Env) -> TestResult {
        env.config(Some("[shell]\nmode = \"background\"\n"))?;
        let result = (|| {
            let text = env.work.join("convert.TxT");
            fs::write(&text, b"hello").map_err(|e| e.to_string())?;
            let jpeg = create_files(&env.work.join("convert"), 1, "photo")?.remove(0);
            for (paths, mode) in [(vec![text.clone()], "slab"), (vec![text, jpeg], "instant")] {
                let items = Pidls::parse(&paths)?.array()?;
                let server = Server::start(&env.pipe, Answer::Ack)?;
                invoke(&command()?, &items)?;
                let messages = server.finish(Duration::from_secs(10));
                ensure!(messages.len() == 1 && messages[0]["mode"] == mode, "{mode}: {messages:?}");
                ensure!(paths_of(&messages[0]) == strings(&paths), "{mode}: paths");
            }
            Ok(())
        })();
        env.config(None)?;
        result
    }

    fn invoke_sends_one_message(env: &Env) -> TestResult {
        let (files, pidls) = env.files_5000()?;
        let items = pidls.array()?;
        let command = command()?;
        let server = Server::start(&env.pipe, Answer::Ack)?;
        let elapsed = invoke(&command, &items)?;
        let messages = server.finish(Duration::from_secs(10));
        ensure!(messages.len() == 1, "expected one message, got {}", messages.len());
        let message = &messages[0];
        ensure!(message["v"] == 1 && message["type"] == "open", "header {message}");
        ensure!(message["mode"] == "slab" && message["source"] == "shell", "mode/source {message}");
        ensure!(paths_of(message) == strings(files), "paths differ from the selection");
        ensure!(env.list_files().is_empty(), "no list file when the instance accepted");
        ensure!(env.stub_records().is_empty(), "no process when the instance accepted");
        println!("    5,000 files delivered over the pipe in {elapsed:?}");
        Ok(())
    }

    fn entries_carry_their_mode(env: &Env) -> TestResult {
        env.config(Some("[shell]\nsubmenu = true\n"))?;
        let result = (|| {
            let files = create_files(&env.work.join("modes"), 3, "mode")?;
            let pidls = Pidls::parse(&files)?;
            let items = pidls.array()?;
            let entries = sub_commands(&command()?)?;
            for (entry, mode) in entries.iter().zip(["instant", "aggressive", "slab"]) {
                let server = Server::start(&env.pipe, Answer::Ack)?;
                invoke(entry, &items)?;
                let messages = server.finish(Duration::from_secs(10));
                ensure!(messages.len() == 1 && messages[0]["mode"] == mode, "{mode}: {messages:?}");
                ensure!(paths_of(&messages[0]) == strings(&files), "{mode}: paths");
            }
            Ok(())
        })();
        env.config(None)?;
        result
    }

    fn default_mode_from_config(env: &Env) -> TestResult {
        env.config(Some("[shell]\nmode = \"background\"\n"))?;
        let result = (|| {
            let files = create_files(&env.work.join("default-mode"), 1, "default")?;
            let pidls = Pidls::parse(&files)?;
            let server = Server::start(&env.pipe, Answer::Ack)?;
            invoke(&command()?, &pidls.array()?)?;
            let messages = server.finish(Duration::from_secs(10));
            ensure!(messages.len() == 1 && messages[0]["mode"] == "instant", "{messages:?}");
            Ok(())
        })();
        env.config(None)?;
        result
    }

    fn virtual_items_are_skipped(env: &Env) -> TestResult {
        let files = create_files(&env.work.join("mixed"), 2, "mixed")?;
        let mut pidls = Pidls::parse(&files)?;
        let mut panel = std::ptr::null_mut();
        let name = wide("::{26EE0668-A00A-44D7-9371-BEB064C98683}");
        // SAFETY: NUL-terminated name; valid out pointer.
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut panel, 0, None) }
            .map_err(os("Control Panel PIDL"))?;
        pidls.0.insert(1, panel);
        let command = command()?;
        let server = Server::start(&env.pipe, Answer::Ack)?;
        invoke(&command, &pidls.array()?)?;
        let messages = server.finish(Duration::from_secs(10));
        ensure!(messages.len() == 1 && paths_of(&messages[0]) == strings(&files), "{messages:?}");

        // Nothing at all to send: no message, no process.
        let only_panel = Pidls(vec![pidls.0.remove(1)]);
        let server = Server::start(&env.pipe, Answer::Ack)?;
        invoke(&command, &only_panel.array()?)?;
        ensure!(server.finish(Duration::from_millis(300)).is_empty(), "a virtual-only selection sends nothing");
        ensure!(env.stub_records().is_empty() && env.list_files().is_empty(), "nor starts anything");
        Ok(())
    }

    /// A file whose NTFS name holds an unpaired surrogate (legal in UTF-16, not in UTF-8).
    fn odd_file(dir: &Path) -> Result<PathBuf, String> {
        use std::os::windows::ffi::OsStringExt;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let name: Vec<u16> = "half ".encode_utf16().chain([0xD83D]).chain(" pair.txt".encode_utf16()).collect();
        let path = dir.join(OsString::from_wide(&name));
        fs::write(&path, b"x").map_err(|e| format!("creating {}: {e}", path.display()))?;
        Ok(path)
    }

    /// Names are handed over exactly as Explorer has them: no replacement characters, no 8.3
    /// aliases, no silently dropped files.
    fn unpaired_surrogate_names_are_exact(env: &Env) -> TestResult {
        let dir = env.work.join("utf16");
        let mut files = create_files(&dir, 2, "plain")?;
        files.insert(1, odd_file(&dir)?);
        let pidls = Pidls::parse(&files)?;
        invoke(&command()?, &pidls.array()?)?;
        let record = env.wait_for_stub();
        let lists = env.list_files();
        let result = (|| {
            ensure!(record?["list_lines"] == 3, "the batch process got all three items");
            ensure!(lists.len() == 1, "one list file, found {}", lists.len());
            let contents = lighter_ipc::list_file::read(&lists[0]).map_err(|e| format!("lighter-ipc read: {e}"))?;
            ensure!(contents.rejected.is_empty(), "rejected lines: {:?}", contents.rejected);
            ensure!(contents.paths == files, "paths changed on the way: {:?}", contents.paths);
            Ok(())
        })();
        env.clean_lists();
        result
    }

    fn twenty_thousand_items(env: &Env) -> TestResult {
        let dir = env.work.join("bulk");
        let paths: Vec<String> = (0..20_000).map(|i| format!(r"{}\photo {i:05}.jpg", dir.display())).collect();
        let pidls = Pidls::simple(&paths)?;
        let items = pidls.array()?;
        let server = Server::start(&env.pipe, Answer::Ack)?;
        let elapsed = invoke(&command()?, &items)?;
        let messages = server.finish(Duration::from_secs(30));
        ensure!(messages.len() == 1, "one message for 20,000 items, got {}", messages.len());
        ensure!(paths_of(&messages[0]) == paths, "all 20,000 paths, in order");
        println!("    20,000 items delivered in {elapsed:?}");
        Ok(())
    }

    fn oversized_selection_goes_by_list(env: &Env) -> TestResult {
        let dir = env.work.join("huge");
        // Long names, but under MAX_PATH so simple PIDLs can represent them.
        let filler = "x".repeat(150);
        let paths: Vec<String> = (0..80_000).map(|i| format!(r"{}\{filler} {i:05}.png", dir.display())).collect();
        ensure!(
            inline_message_len(&paths.iter().map(PathBuf::from).collect::<Vec<_>>()) > INLINE_LIMIT_BYTES,
            "fixture must exceed the inline limit"
        );
        let pidls = Pidls::simple(&paths)?;
        let items = pidls.array()?;
        let server = Server::start(&env.pipe, Answer::Ack)?;
        let elapsed = invoke(&command()?, &items)?;
        let messages = server.finish(Duration::from_secs(60));
        ensure!(messages.len() == 1, "one message, got {}", messages.len());
        let message = &messages[0];
        ensure!(message["type"] == "open_list" && message["mode"] == "slab", "{}", message["type"]);
        let list = PathBuf::from(message["list"].as_str().ok_or("no list path")?);
        ensure!(list.parent() == Some(env.temp.as_path()), "list file {} outside %TEMP%", list.display());
        let text = fs::read_to_string(&list).map_err(|e| e.to_string())?;
        fs::remove_file(&list).map_err(|e| e.to_string())?;
        ensure!(text.lines().eq(paths.iter().map(String::as_str)), "list file contents");
        println!("    80,000 long paths ({} MiB) handed over as a list file in {elapsed:?}", text.len() >> 20);
        Ok(())
    }

    fn fallback_starts_one_batch(env: &Env) -> TestResult {
        let (files, pidls) = env.files_5000()?;
        let elapsed = invoke(&command()?, &pidls.array()?)?;
        let record = env.wait_for_stub()?;
        let lists = env.list_files();
        let result = (|| {
            ensure!(lists.len() == 1, "one list file, found {}", lists.len());
            let list = &lists[0];
            let args: Vec<&str> = record["args"].as_array().ok_or("args")?.iter().filter_map(Value::as_str).collect();
            ensure!(args == ["--from-list", list.to_str().ok_or("list path")?, "--mode", "slab"], "arguments {args:?}");
            ensure!(Path::new(record["cwd"].as_str().unwrap_or_default()) == env.install, "working directory");
            ensure!(record["list_lines"] == 5_000, "the stub read {} lines", record["list_lines"]);
            let text = fs::read_to_string(list).map_err(|e| e.to_string())?;
            ensure!(!text.starts_with('\u{FEFF}') && text.ends_with('\n'), "UTF-8 without BOM, newline-terminated");
            ensure!(text.lines().map(str::to_owned).eq(strings(files)), "list contents");
            // The CLI reads it with lighter-ipc's list-file reader and may delete it as a batch file.
            ensure!(lighter_ipc::list_file::is_batch_file(list), "{} is not named like a batch file", list.display());
            let contents = lighter_ipc::list_file::read(list).map_err(|e| format!("lighter-ipc read: {e}"))?;
            ensure!(contents.rejected.is_empty() && contents.paths == *files, "lighter-ipc reads the list differently");
            ensure!(env.stub_records().is_empty(), "exactly one process");
            Ok(())
        })();
        env.clean_lists();
        println!("    no instance: 5,000 files handed to one lighter.exe in {elapsed:?}");
        result
    }

    fn refused_message_falls_back(env: &Env) -> TestResult {
        let files = create_files(&env.work.join("refused"), 3, "refused")?;
        let pidls = Pidls::parse(&files)?;
        let server = Server::start(&env.pipe, Answer::Refuse)?;
        invoke(&command()?, &pidls.array()?)?;
        let messages = server.finish(Duration::from_secs(10));
        let record = env.wait_for_stub();
        env.clean_lists();
        ensure!(messages.len() == 1, "the instance was asked first");
        ensure!(record?["list_lines"] == 3, "the batch process got the selection");
        Ok(())
    }

    fn busy_instance_is_not_waited_on(env: &Env) -> TestResult {
        let files = create_files(&env.work.join("busy"), 2, "busy")?;
        let pidls = Pidls::parse(&files)?;
        let server = Server::start(&env.pipe, Answer::Silent)?;
        // Occupy the only pipe instance so the command sees ERROR_PIPE_BUSY.
        let blocker = fs::OpenOptions::new().read(true).write(true).open(&env.pipe).map_err(|e| e.to_string())?;
        let elapsed = invoke(&command()?, &pidls.array()?)?;
        drop(blocker);
        server.finish(Duration::from_secs(10));
        let record = env.wait_for_stub();
        env.clean_lists();
        ensure!(record?["list_lines"] == 2, "fell back to a batch process");
        ensure!(elapsed < Duration::from_millis(1_500), "a busy instance delayed Invoke by {elapsed:?}");
        println!("    busy instance: fell back after {elapsed:?}");
        Ok(())
    }

    fn silent_instance_is_not_duplicated(env: &Env) -> TestResult {
        let files = create_files(&env.work.join("silent"), 2, "silent")?;
        let pidls = Pidls::parse(&files)?;
        let server = Server::start(&env.pipe, Answer::Silent)?;
        let elapsed = invoke(&command()?, &pidls.array()?)?;
        let messages = server.finish(Duration::from_secs(10));
        ensure!(messages.len() == 1, "delivered once");
        ensure!(elapsed < Duration::from_millis(1_800), "waited {elapsed:?} for a reply");
        std::thread::sleep(Duration::from_millis(500));
        ensure!(
            env.stub_records().is_empty() && env.list_files().is_empty(),
            "a delivered but unacknowledged selection must not be processed twice"
        );
        Ok(())
    }

    fn missing_cli_leaves_nothing_behind(env: &Env) -> TestResult {
        let exe = env.install.join("lighter.exe");
        let parked = env.install.join("lighter.exe.parked");
        fs::rename(&exe, &parked).map_err(|e| e.to_string())?;
        let result = (|| {
            let files = create_files(&env.work.join("missing"), 1, "missing")?;
            let pidls = Pidls::parse(&files)?;
            ensure!(invoke(&command()?, &pidls.array()?).is_err(), "Invoke reports the failure");
            ensure!(env.list_files().is_empty(), "the list file is removed again");
            Ok(())
        })();
        fs::rename(&parked, &exe).map_err(|e| e.to_string())?;
        result
    }

    /// The instance side of lighter-ipc accepts what the command sends and its ack is understood
    /// (an unacknowledged message would hold `Invoke` for the full reply timeout).
    fn real_ipc_server_accepts_the_selection(env: &Env) -> TestResult {
        use lighter_ipc::{Endpoint, IpcServer, Mode, Request, Source};

        let mut files = create_files(&env.work.join("ipc"), 3, "ipc")?;
        files.push(odd_file(&env.work.join("ipc"))?);
        let pidls = Pidls::parse(&files)?;
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (done_tx, done_rx) = mpsc::channel::<Option<Request>>();
        let pipe = env.pipe.clone();
        let server = std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(e) => return drop(ready_tx.send(Err(e.to_string()))),
            };
            runtime.block_on(async move {
                let bound = Endpoint::named_pipe(pipe).map_err(|e| e.to_string()).and_then(|endpoint| {
                    IpcServer::try_bind_at(endpoint)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| "pipe already taken".to_owned())
                });
                let mut server = match bound {
                    Ok(server) => server,
                    Err(e) => return drop(ready_tx.send(Err(e))),
                };
                let _ = ready_tx.send(Ok(()));
                let received = match tokio::time::timeout(Duration::from_secs(20), server.recv()).await {
                    Ok(Some((request, responder))) => {
                        let accepted = if let Request::Open { paths, .. } = &request { paths.len() as u64 } else { 0 };
                        responder.ack(accepted);
                        Some(request)
                    }
                    _ => None,
                };
                let _ = done_tx.send(received);
                // Let the connection task write the ack before the server shuts down.
                tokio::time::sleep(Duration::from_millis(300)).await;
            });
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())??;
        let elapsed = invoke(&command()?, &pidls.array()?);
        let request = done_rx.recv_timeout(Duration::from_secs(25)).ok().flatten();
        let _ = server.join();
        let elapsed = elapsed?;
        match request {
            Some(Request::Open { mode: Some(Mode::Slab), source: Source::Shell, action: None, paths })
                if paths == files => {}
            other => return Err(format!("lighter-ipc decoded {other:?}")),
        }
        ensure!(elapsed < Duration::from_millis(900), "the ack was not understood: Invoke took {elapsed:?}");
        ensure!(env.stub_records().is_empty() && env.list_files().is_empty(), "no fallback after an ack");
        Ok(())
    }

    /// The classic menu, driven the way Explorer drives it: the registry verb appears for a
    /// 20-item selection (past the 15-item default limit) and one invocation receives all items.
    fn classic_menu_end_to_end(env: &Env) -> Outcome {
        let status = LegacyMenuStatus::read(TEST_VERB, TEST_CLSID_BRACED);
        ensure!(status.is_complete(), "registration incomplete: {status:?}");
        ensure!(status.com_server.as_deref() == Some(env.dll.as_path()), "InprocServer32 {:?}", status.com_server);

        let files = create_files(&env.work.join("classic"), 20, "classic")?;
        let pidls = Pidls::parse(&files)?;
        // SAFETY: valid absolute PIDL.
        let folder: IShellFolder = unsafe { SHBindToParent(pidls.0[0], None) }.map_err(os("SHBindToParent"))?;
        // SAFETY: each PIDL is valid; ILFindLastID points into it.
        let children: Vec<*const ITEMIDLIST> =
            pidls.0.iter().map(|&p| unsafe { ILFindLastID(p) } as *const _).collect();
        // SAFETY: child PIDLs of `folder`.
        let menu_handler: IContextMenu =
            unsafe { folder.GetUIObjectOf(HWND::default(), &children, None) }.map_err(os("GetUIObjectOf"))?;
        // SAFETY: plain menu calls; the menu is destroyed below.
        let menu = unsafe { CreatePopupMenu() }.map_err(os("CreatePopupMenu"))?;
        let found = (|| {
            // SAFETY: valid menu handle.
            let hr = unsafe { menu_handler.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL) };
            ensure!(hr.is_ok(), "QueryContextMenu: {hr:?}");
            // SAFETY: valid menu handle.
            for position in 0..unsafe { GetMenuItemCount(Some(menu)) } {
                // SAFETY: valid menu handle and position.
                let id = unsafe { GetMenuItemID(menu, position) };
                if id == u32::MAX || id == 0 {
                    continue;
                }
                let mut verb = [0u16; 128];
                // SAFETY: GCS_VERBW writes UTF-16 into the buffer, bounded by its length.
                let ok = unsafe {
                    menu_handler.GetCommandString(
                        (id - 1) as usize,
                        GCS_VERBW,
                        None,
                        PSTR(verb.as_mut_ptr().cast()),
                        verb.len() as u32,
                    )
                };
                let len = verb.iter().position(|&u| u == 0).unwrap_or(verb.len());
                if ok.is_ok() && String::from_utf16_lossy(&verb[..len]) == TEST_VERB {
                    let mut text = [0u16; 256];
                    // SAFETY: valid menu handle and buffer.
                    let n = unsafe { GetMenuStringW(menu, id, Some(&mut text), MF_BYCOMMAND) };
                    return Ok((id, String::from_utf16_lossy(&text[..n.max(0) as usize])));
                }
            }
            Err("the test verb is not in the context menu for 20 files".to_owned())
        })();
        let result = match found {
            Ok((id, text)) => {
                let server = Server::start(&env.pipe, Answer::Ack)?;
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
                    lpVerb: PCSTR((id - 1) as usize as *const u8),
                    lpVerbW: PCWSTR((id - 1) as usize as *const u16),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                // SAFETY: `info` is a complete CMINVOKECOMMANDINFOEX, which starts with CMINVOKECOMMANDINFO.
                let invoked = unsafe { menu_handler.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO) };
                let messages = server.finish(Duration::from_secs(15));
                invoked.map_err(os("InvokeCommand"))?;
                ensure!(messages.len() == 1, "one message for the classic verb, got {}", messages.len());
                ensure!(paths_of(&messages[0]) == strings(&files), "all 20 items in one invocation");
                println!("    classic menu shows {text:?} and passes all 20 items in one invocation");
                Ok(None)
            }
            Err(_) if lighter_shell_ext::is_administrator() => {
                Ok(Some("elevated shell ignores HKCU context menu verbs".to_owned()))
            }
            Err(err) => Err(err),
        };
        // SAFETY: menu created above.
        let _ = unsafe { DestroyMenu(menu) };
        result
    }

    /// The classic menu builds the `Lighter ▸` cascade from the same handler when the submenu is
    /// switched on, and each entry carries its own mode.
    fn classic_menu_submenu(env: &Env) -> Outcome {
        let before = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        if before.surface == MenuSurface::Legacy {
            return Ok(Some(format!(
                "Lighter's classic context menu is already installed ({}); submenu collides on title \"Lighter\"",
                before.surface
            )));
        }
        env.config(Some("[shell]\nsubmenu = true\n"))?;
        let result = (|| {
            let files = create_files(&env.work.join("classic-submenu"), 2, "cascade")?;
            let pidls = Pidls::parse(&files)?;
            // SAFETY: valid absolute PIDL.
            let folder: IShellFolder = unsafe { SHBindToParent(pidls.0[0], None) }.map_err(os("SHBindToParent"))?;
            // SAFETY: each PIDL is valid; ILFindLastID points into it.
            let children: Vec<*const ITEMIDLIST> =
                pidls.0.iter().map(|&p| unsafe { ILFindLastID(p) } as *const _).collect();
            // SAFETY: child PIDLs of `folder`.
            let handler: IContextMenu =
                unsafe { folder.GetUIObjectOf(HWND::default(), &children, None) }.map_err(os("GetUIObjectOf"))?;
            // SAFETY: plain menu call; destroyed below.
            let menu = unsafe { CreatePopupMenu() }.map_err(os("CreatePopupMenu"))?;
            let outcome: Outcome = (|| {
                // SAFETY: valid menu handle.
                let hr = unsafe { handler.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL) };
                ensure!(hr.is_ok(), "QueryContextMenu: {hr:?}");
                let menu3: Option<IContextMenu3> = handler.cast().ok();
                let mut seen = Vec::new();
                // SAFETY: valid menu handle.
                for position in 0..unsafe { GetMenuItemCount(Some(menu)) } {
                    let text = menu_text(menu, position as u32);
                    // SAFETY: valid menu handle and position.
                    let sub = unsafe { GetSubMenu(menu, position) };
                    seen.push(format!("{text:?}{}", if sub.is_invalid() { "" } else { " ▸" }));
                    if text != "Lighter" || sub.is_invalid() {
                        continue;
                    }
                    // Explorer fills cascades when they open.
                    if let Some(menu3) = &menu3 {
                        // SAFETY: the message Explorer sends before showing the popup.
                        let _ = unsafe {
                            menu3.HandleMenuMsg(WM_INITMENUPOPUP, WPARAM(sub.0 as usize), LPARAM(position as isize))
                        };
                    }
                    // SAFETY: valid submenu handle.
                    let entries: Vec<(u32, String)> = (0..unsafe { GetMenuItemCount(Some(sub)) })
                        // SAFETY: valid submenu handle and position.
                        .map(|p| (unsafe { GetMenuItemID(sub, p) }, menu_text(sub, p as u32)))
                        .collect();
                    let titles: Vec<&str> = entries.iter().map(|(_, t)| t.as_str()).collect();
                    ensure!(
                        titles == ["Make Lighter", "Make Lighter (Aggressive)", "Open in Lighter\u{2026}"],
                        "cascade entries {titles:?}"
                    );
                    let (id, _) = entries[1];
                    let server = Server::start(&env.pipe, Answer::Ack)?;
                    let info = CMINVOKECOMMANDINFOEX {
                        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                        fMask: SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
                        lpVerb: PCSTR((id - 1) as usize as *const u8),
                        lpVerbW: PCWSTR((id - 1) as usize as *const u16),
                        nShow: SW_SHOWNORMAL.0,
                        ..Default::default()
                    };
                    // SAFETY: `info` is a complete CMINVOKECOMMANDINFOEX.
                    let invoked = unsafe { handler.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO) };
                    let messages = server.finish(Duration::from_secs(15));
                    invoked.map_err(os("InvokeCommand"))?;
                    ensure!(messages.len() == 1 && messages[0]["mode"] == "aggressive", "{messages:?}");
                    ensure!(paths_of(&messages[0]) == strings(&files), "both items");
                    println!("    classic menu cascades Lighter ▸ {titles:?}");
                    return Ok(None);
                }
                if lighter_shell_ext::is_administrator() {
                    return Ok(Some("elevated shell ignores HKCU context menu verbs".to_owned()));
                }
                Err(format!("no Lighter cascade in the classic menu: {}", seen.join(", ")))
            })();
            // SAFETY: menu created above.
            let _ = unsafe { DestroyMenu(menu) };
            outcome
        })();
        env.config(None)?;
        result
    }

    fn menu_text(menu: HMENU, position: u32) -> String {
        let mut text = [0u16; 256];
        // SAFETY: valid menu handle and buffer.
        let n = unsafe { GetMenuStringW(menu, position, Some(&mut text), MF_BYPOSITION) };
        String::from_utf16_lossy(&text[..n.max(0) as usize])
    }

    /// `install` / `status` / `uninstall` against the real registration, only when Lighter is
    /// not installed for this user (so a developer's setup is never replaced).
    fn install_status_uninstall(env: &Env) -> Outcome {
        let before = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        if before.surface != MenuSurface::NotInstalled {
            return Ok(Some(format!("Lighter's shell integration is already installed ({})", before.surface)));
        }
        let outcome = (|| {
            let report = lighter_shell_ext::install(&InstallOptions::new(&env.install)).map_err(|e| e.to_string())?;
            // Without a package next to the DLL every Windows version ends up in the classic menu.
            ensure!(report.surface == MenuSurface::Legacy && report.package.is_none(), "{report}");
            if lighter_shell_ext::os_build() >= 22000 {
                let reason = report.fallback.as_deref().unwrap_or_default();
                ensure!(reason.contains(PACKAGE_FILE_NAME), "Windows 11 explains why the top-level menu is missing");
                ensure!(report.to_string().lines().next().is_some_and(|l| l.contains(reason)), "{report}");
                let recorded = lighter_shell_ext::status().map_err(|e| e.to_string())?.user.reason;
                ensure!(recorded.as_deref() == Some(reason), "status shows the reason: {recorded:?}");
            }
            let status = lighter_shell_ext::status().map_err(|e| e.to_string())?;
            ensure!(status.surface == MenuSurface::Legacy, "status after install: {status}");
            ensure!(status.legacy.com_server.as_deref() == Some(env.dll.as_path()), "handler path");
            Ok(())
        })();
        let removed = lighter_shell_ext::uninstall(&UninstallOptions::new(&env.install)).map_err(|e| e.to_string());
        outcome?;
        ensure!(removed?.removed_legacy, "uninstall reports the removal");
        let after = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        ensure!(after.surface == MenuSurface::NotInstalled, "status after uninstall: {after}");
        ensure!(
            !lighter_shell_ext::uninstall(&UninstallOptions::new(&env.install))
                .map_err(|e| e.to_string())?
                .removed_legacy,
            "second uninstall is a no-op"
        );
        Ok(None)
    }

    fn makeappx_accepts_layout(env: &Env) -> Outcome {
        let tools = match SdkTools::locate() {
            Ok(tools) => tools,
            Err(e) => return Ok(Some(e.to_string())),
        };
        let layout = env.root.join("layout");
        let manifest = SparseManifest::new("CN=Lighter Test, O=Lighter, C=US", PackageVersion::of_crate());
        package::write_layout(&layout, &manifest).map_err(|e| e.to_string())?;
        let msix = env.root.join("out").join(PACKAGE_FILE_NAME);
        tools.pack(&layout, &msix).map_err(|e| e.to_string())?;
        let size = fs::metadata(&msix).map_err(|e| e.to_string())?.len();
        ensure!(size > 1024, "package is {size} bytes");

        if std::env::var_os("LIGHTER_TEST_SIGNING").is_none_or(|v| v != "1") {
            println!("    MakeAppx packed the layout ({size} bytes); set LIGHTER_TEST_SIGNING=1 to also sign it");
            return Ok(None);
        }
        let certificate =
            lighter_shell_ext::create_dev_certificate("CN=Lighter Test, O=Lighter, C=US", &env.root.join("cert"))
                .map_err(|e| e.to_string())?;
        ensure!(certificate.subject == manifest.publisher, "certificate subject {:?}", certificate.subject);
        let subject = lighter_shell_ext::certificate_subject(&certificate.pfx, Some(&certificate.password))
            .map_err(|e| e.to_string())?;
        ensure!(subject == manifest.publisher, "subject read back as {subject:?}");
        tools.sign(&msix, &certificate.signer()).map_err(|e| e.to_string())?;
        let bytes = fs::read(&msix).map_err(|e| e.to_string())?;
        ensure!(bytes.windows(17).any(|w| w == b"AppxSignature.p7x"), "package carries a signature");
        Ok(None)
    }

    fn sparse_registration(env: &Env) -> Outcome {
        if !lighter_shell_ext::developer_mode_enabled() {
            return Ok(Some(
                "Developer Mode is off; sparse registration verified by build and MakeAppx only".to_owned(),
            ));
        }
        if lighter_shell_ext::status().map_err(|e| e.to_string())?.package.is_some() {
            return Ok(Some("a Lighter.ShellExtension package is already registered".to_owned()));
        }
        let layout = env.install.join("sparse");
        let manifest = SparseManifest::new("CN=Lighter Test", PackageVersion::of_crate());
        package::write_layout(&layout, &manifest).map_err(|e| e.to_string())?;
        package::write_layout(&env.install, &manifest).map_err(|e| e.to_string())?;
        let registered = lighter_shell_ext::register_sparse_manifest(&layout.join("AppxManifest.xml"), &env.install);
        let removed = lighter_shell_ext::unregister_sparse_package();
        let package = registered.map_err(|e| e.to_string())?;
        ensure!(package.development_mode, "registered in development mode");
        ensure!(package.external_location.as_deref() == Some(env.install.as_path()), "{package:?}");
        ensure!(removed.map_err(|e| e.to_string())?.len() == 1, "removed again");
        Ok(None)
    }

    /// A package publisher no real installation uses, so the certificate created for it is
    /// recognisably this test's.
    fn test_publisher() -> String {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        format!("CN=Lighter shell test {:08x}", (nanos as u64 ^ u64::from(std::process::id())) as u32)
    }

    /// Packs an unsigned `Lighter.ShellExtension.msix` for `publisher` into `install`, with the
    /// logos beside it as the installers lay them out. `None` without MakeAppx.
    fn pack_unsigned(env: &Env, install: &Path, publisher: &str) -> Result<Option<PathBuf>, String> {
        let tools = match SdkTools::locate() {
            Ok(tools) => tools,
            Err(_) => return Ok(None),
        };
        let layout = env.root.join(format!("layout-{}", publisher.len() + install.as_os_str().len()));
        let manifest = SparseManifest::new(publisher.to_owned(), PackageVersion::of_crate());
        package::write_layout(&layout, &manifest).map_err(|e| e.to_string())?;
        package::write_layout(install, &manifest).map_err(|e| e.to_string())?;
        let msix = install.join(PACKAGE_FILE_NAME);
        tools.pack(&layout, &msix).map_err(|e| e.to_string())?;
        Ok(Some(msix))
    }

    /// The installed command as Explorer gets it: from the package's COM surrogate
    /// (`CLSCTX_LOCAL_SERVER`) or from the registry (`CLSCTX_INPROC_SERVER`).
    fn installed_title(context: windows::Win32::System::Com::CLSCTX) -> Result<String, String> {
        // SAFETY: plain activation of the installed class.
        let command: IExplorerCommand = unsafe { CoCreateInstance(&INSTALLED_CLSID, None::<&IUnknown>, context) }
            .map_err(os("CoCreateInstance"))?;
        title(&command)
    }

    fn ours(certificates: &[lighter_shell_ext::TrustedCertificate], publisher: &str) -> usize {
        certificates.iter().filter(|c| c.subject == publisher).count()
    }

    /// `lighter shell install` from a release layout (unsigned package beside the DLL): the
    /// package is signed on this PC with a uniquely named certificate. Windows registers it when
    /// it trusts that certificate; when it does not (it reads `TrustedPeople` of the machine, not
    /// of the user), the classic menu is used and the reason recorded. Either way uninstall leaves
    /// no package, certificate, key, registry value or work folder, and no locked DLL.
    fn signed_on_this_pc(env: &Env) -> Outcome {
        if lighter_shell_ext::os_build() < 22000 {
            return Ok(Some("Windows 10 uses the classic menu".to_owned()));
        }
        let before = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        if before.surface != MenuSurface::NotInstalled || before.package.is_some() {
            return Ok(Some(format!("Lighter's shell integration is already installed ({})", before.surface)));
        }
        let publisher = test_publisher();
        let Some(msix) = pack_unsigned(env, &env.install, &publisher)? else {
            return Ok(Some("MakeAppx not found".to_owned()));
        };
        let outcome = (|| {
            let report = lighter_shell_ext::install(&InstallOptions::new(&env.install)).map_err(|e| e.to_string())?;
            let status = lighter_shell_ext::status().map_err(|e| e.to_string())?;
            match report.surface {
                MenuSurface::TopLevel => {
                    let package = status.package.as_ref().ok_or("status shows the package")?;
                    ensure!(package.external_location.as_deref() == Some(env.install.as_path()), "{package:?}");
                    ensure!(report.certificate.is_some() && status.user.certificate == report.certificate, "{status}");
                    ensure!(ours(&status.certificates, &publisher) == 1, "certificate trusted: {status}");
                    ensure!(!status.legacy.files && !status.legacy.directories, "no classic verbs beside the package");
                    let title = installed_title(CLSCTX_LOCAL_SERVER)?;
                    ensure!(title == lighter_shell_ext::TITLE, "title {title:?}");
                    println!("    top-level menu: {} signed on this PC, activated out of process", package.full_name);
                }
                MenuSurface::Legacy => {
                    let reason = report.fallback.clone().unwrap_or_default();
                    ensure!(
                        reason.contains("0x800B0109"),
                        "only an untrusted certificate explains a fallback: {reason}"
                    );
                    ensure!(
                        status.user.reason.as_deref() == Some(reason.as_str()),
                        "status shows the reason: {status}"
                    );
                    ensure!(status.package.is_none(), "no package after the fallback");
                    ensure!(ours(&status.certificates, &publisher) == 0, "the certificate is taken back: {status}");
                    ensure!(
                        status.legacy.com_server.as_deref() == Some(env.dll.as_path()),
                        "classic handler: {status}"
                    );
                    let title = installed_title(CLSCTX_INPROC_SERVER)?;
                    ensure!(title == lighter_shell_ext::TITLE, "title {title:?}");
                    println!("    classic menu, signed on this PC but not trusted for the user: {reason}");
                }
                other => return Err(format!("unexpected surface {other}: {report}")),
            }
            Ok(())
        })();
        let removed = lighter_shell_ext::uninstall(&UninstallOptions::new(&env.install)).map_err(|e| e.to_string());
        let after = lighter_shell_ext::status().map_err(|e| e.to_string());
        let _ = fs::remove_file(&msix);
        outcome?;
        let removed = removed?;
        for note in &removed.notes {
            println!("    {note}");
        }
        let after = after?;
        ensure!(after.surface == MenuSurface::NotInstalled && after.package.is_none(), "after uninstall: {after}");
        ensure!(ours(&after.certificates, &publisher) == 0, "certificate left behind: {after}");
        ensure!(after.user == lighter_shell_ext::Registration::default(), "state left behind: {:?}", after.user);
        let work = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Lighter").join("shell"));
        ensure!(work.is_none_or(|w| !w.exists()), "work folder left behind");
        // The installer can delete the DLL right away, loaded or not.
        fs::OpenOptions::new().write(true).open(&env.dll).map_err(|e| format!("{DLL_NAME} is still locked: {e}"))?;
        Ok(None)
    }

    /// `--all-users` never registers a DLL that a standard user could replace: as a standard user
    /// it asks for elevation, as an administrator it refuses this (user-writable) folder.
    fn all_users_refuses_a_user_folder(env: &Env) -> Outcome {
        if lighter_shell_ext::is_administrator() {
            // An elevated runner's temp folder has no non-admin writers, so create a
            // user-writable subfolder to exercise the all-users write-safety refusal.
            let user_dir = env.work.join("user-writable-install");
            std::fs::create_dir_all(&user_dir).map_err(|e| e.to_string())?;
            for entry in std::fs::read_dir(&env.install).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                if entry.file_type().map_err(|e| e.to_string())?.is_file() {
                    std::fs::copy(entry.path(), user_dir.join(entry.file_name())).map_err(|e| e.to_string())?;
                }
            }
            let grant = std::process::Command::new("icacls")
                .arg(&user_dir)
                .args(["/grant", "*S-1-5-32-545:(OI)(CI)M", "/T", "/Q"])
                .output()
                .map_err(|e| format!("running icacls: {e}"))?;
            ensure!(grant.status.success(), "icacls failed: {}", String::from_utf8_lossy(&grant.stderr));
            let options = InstallOptions::new(&user_dir).for_scope(Scope::Machine);
            let result = lighter_shell_ext::install(&options);
            if result.is_ok() {
                let cleanup = lighter_shell_ext::UninstallOptions::new(&user_dir).for_scope(Scope::Machine);
                let _ = lighter_shell_ext::uninstall(&cleanup);
            }
            let _ = std::fs::remove_dir_all(&user_dir);
            let refused = result.err().ok_or("all-users install of a user-writable folder succeeded")?;
            let text = refused.to_string();
            ensure!(text.contains("refusing") && text.contains(&user_dir.display().to_string()), "{text}");
        } else {
            let options = InstallOptions::new(&env.install).for_scope(Scope::Machine);
            let refused =
                lighter_shell_ext::install(&options).err().ok_or("all-users install of a temp folder succeeded")?;
            let text = refused.to_string();
            ensure!(text.contains("administrator"), "{text}");
        }
        let status = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        ensure!(status.machine == lighter_shell_ext::Registration::default(), "nothing recorded: {:?}", status.machine);
        Ok(None)
    }

    /// The per-machine path end to end (elevated runs only, as on CI): an install directory under
    /// Program Files, the package signed with a certificate in `LocalMachine\TrustedPeople`,
    /// provisioned for every account and registered for this one; then deprovisioned and removed.
    fn all_users_signed_on_this_pc(env: &Env) -> Outcome {
        if !lighter_shell_ext::is_administrator() {
            return Ok(Some("needs an elevated prompt (CI runs it)".to_owned()));
        }
        if lighter_shell_ext::os_build() < 22000 {
            return Ok(Some("Windows 10 uses the classic menu".to_owned()));
        }
        let before = lighter_shell_ext::status().map_err(|e| e.to_string())?;
        if before.surface != MenuSurface::NotInstalled || before.machine_install.is_some() {
            return Ok(Some(format!("Lighter's shell integration is already installed ({})", before.surface)));
        }
        let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from).ok_or("no %ProgramFiles%")?;
        let install = program_files.join(format!("Lighter shell test {}", std::process::id()));
        fs::create_dir(&install).map_err(|e| format!("creating {}: {e}", install.display()))?;
        let outcome = (|| {
            fs::copy(&env.dll, install.join(DLL_NAME)).map_err(|e| e.to_string())?;
            fs::copy(env.install.join("lighter.exe"), install.join("lighter.exe")).map_err(|e| e.to_string())?;
            let publisher = test_publisher();
            if pack_unsigned(env, &install, &publisher)?.is_none() {
                return Ok(Some("MakeAppx not found".to_owned()));
            }
            let options = InstallOptions::new(&install).for_scope(Scope::Machine);
            let installed = lighter_shell_ext::install(&options).map_err(|e| e.to_string());
            let status = lighter_shell_ext::status().map_err(|e| e.to_string());
            let title = installed_title(CLSCTX_LOCAL_SERVER);
            let removed = lighter_shell_ext::uninstall(&UninstallOptions::new(&install).for_scope(Scope::Machine))
                .map_err(|e| e.to_string());
            let after = lighter_shell_ext::status().map_err(|e| e.to_string())?;
            let report = installed?;
            ensure!(report.surface == MenuSurface::TopLevel, "{report}");
            let status = status?;
            ensure!(ours(&status.certificates, &publisher) == 1, "{status}");
            ensure!(status.machine.package.is_some() && status.package.is_some(), "{status}");
            ensure!(title? == lighter_shell_ext::TITLE, "out-of-process activation");
            ensure!(!removed?.removed_packages.is_empty(), "uninstall removes the package");
            ensure!(after.package.is_none() && ours(&after.certificates, &publisher) == 0, "{after}");
            ensure!(after.machine == lighter_shell_ext::Registration::default(), "{:?}", after.machine);
            Ok(None)
        })();
        let deadline = Instant::now() + Duration::from_secs(30);
        while let Err(e) = fs::remove_dir_all(&install) {
            if e.kind() == std::io::ErrorKind::NotFound {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("could not remove {}: {e}", install.display()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        outcome
    }

    // ---------------------------------------------------------------------------------------
    // Runner

    /// `Ok(Some(reason))` means skipped.
    type Outcome = Result<Option<String>, String>;

    enum Test {
        Always(fn(&Env) -> TestResult),
        MaySkip(fn(&Env) -> Outcome),
    }

    impl Test {
        fn run(&self, env: &Env) -> Outcome {
            match self {
                Test::Always(test) => test(env).map(|()| None),
                Test::MaySkip(test) => test(env),
            }
        }
    }

    pub fn main() -> ExitCode {
        let args: Vec<OsString> = std::env::args_os().collect();
        if args.get(1).is_some_and(|a| a == "--from-list") {
            return record_stub(&args);
        }
        let filters: Vec<String> =
            args.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).filter(|a| !a.starts_with('-')).collect();

        // SAFETY: initializes COM for this (main) thread as an STA, as Explorer's UI threads are.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
            eprintln!("CoInitializeEx: {e}");
            return ExitCode::FAILURE;
        }
        let env = match Env::setup() {
            Ok(env) => env,
            Err(e) => {
                eprintln!("setup failed: {e}");
                let _ = unregister_legacy_menu(TEST_VERB, TEST_CLSID_BRACED);
                return ExitCode::FAILURE;
            }
        };

        let tests = [
            ("dll_resources_and_exports", Test::Always(dll_resources_and_exports)),
            ("metadata_single_command", Test::Always(metadata_single_command)),
            ("metadata_submenu", Test::Always(metadata_submenu)),
            ("state_follows_selection", Test::Always(state_follows_selection)),
            ("text_only_opens_the_app", Test::Always(text_only_opens_the_app)),
            ("invoke_sends_one_message", Test::Always(invoke_sends_one_message)),
            ("entries_carry_their_mode", Test::Always(entries_carry_their_mode)),
            ("default_mode_from_config", Test::Always(default_mode_from_config)),
            ("virtual_items_are_skipped", Test::Always(virtual_items_are_skipped)),
            ("unpaired_surrogate_names_are_exact", Test::Always(unpaired_surrogate_names_are_exact)),
            ("twenty_thousand_items", Test::Always(twenty_thousand_items)),
            ("oversized_selection_goes_by_list", Test::Always(oversized_selection_goes_by_list)),
            ("fallback_starts_one_batch", Test::Always(fallback_starts_one_batch)),
            ("refused_message_falls_back", Test::Always(refused_message_falls_back)),
            ("busy_instance_is_not_waited_on", Test::Always(busy_instance_is_not_waited_on)),
            ("silent_instance_is_not_duplicated", Test::Always(silent_instance_is_not_duplicated)),
            ("missing_cli_leaves_nothing_behind", Test::Always(missing_cli_leaves_nothing_behind)),
            ("real_ipc_server_accepts_the_selection", Test::Always(real_ipc_server_accepts_the_selection)),
            ("classic_menu_end_to_end", Test::MaySkip(classic_menu_end_to_end)),
            ("classic_menu_submenu", Test::MaySkip(classic_menu_submenu)),
            ("install_status_uninstall", Test::MaySkip(install_status_uninstall)),
            ("makeappx_accepts_layout", Test::MaySkip(makeappx_accepts_layout)),
            ("sparse_registration", Test::MaySkip(sparse_registration)),
            ("all_users_refuses_a_user_folder", Test::MaySkip(all_users_refuses_a_user_folder)),
            ("all_users_signed_on_this_pc", Test::MaySkip(all_users_signed_on_this_pc)),
            // Last: uninstall may move the DLL this process has loaded out of the install folder.
            ("signed_on_this_pc", Test::MaySkip(signed_on_this_pc)),
        ];

        let (mut passed, mut failed, mut skipped) = (0, 0, 0);
        for (name, test) in &tests {
            if !filters.is_empty() && !filters.iter().any(|f| name.contains(f.as_str())) {
                continue;
            }
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| test.run(&env))).unwrap_or_else(|panic| {
                let text = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()));
                Err(format!("panicked: {}", text.unwrap_or_default()))
            });
            // A failing test must not leak list files or stub records into the next one.
            env.clean_lists();
            for record in env.stub_records() {
                let _ = fs::remove_file(record);
            }
            match outcome {
                Ok(None) => {
                    passed += 1;
                    println!("test {name} ... ok ({:?})", started.elapsed());
                }
                Ok(Some(reason)) => {
                    skipped += 1;
                    println!("test {name} ... skipped: {reason}");
                }
                Err(e) => {
                    failed += 1;
                    println!("test {name} ... FAILED: {e}");
                }
            }
        }

        let problems = env.teardown();
        for problem in &problems {
            println!("cleanup: {problem}");
        }
        println!("\ntest result: {passed} passed; {failed} failed; {skipped} skipped");
        if failed == 0 && problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
    }
}
