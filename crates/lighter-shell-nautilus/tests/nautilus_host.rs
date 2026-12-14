//! Loads the built `libnautilus_lighter.so` into a GObject host the way Nautilus does and drives
//! it through the real `libnautilus-extension`:
//!
//! - opens the extension with `RTLD_LAZY | RTLD_LOCAL`, as `g_module_open` does, after the
//!   extension library is loaded globally (Nautilus links it);
//! - registers it through a `GTypeModule`, instantiates the listed provider and calls its
//!   `get_file_items` vfunc with `NautilusFileInfo` objects (a test implementation of the
//!   interface) for local, remote, virtual and Recent items;
//! - activates the menu items and checks what reaches a real `lighter-ipc` instance, or, without
//!   one, what a stub `lighter` on `PATH` is started with;
//! - checks that every file reference the menus take is released again.
//!
//! Needs `libnautilus-extension.so.4` (Nautilus 43+) or `.so.1` (Nautilus 3.x, 42); without
//! one it reports a skip, or fails when `LIGHTER_TEST_REQUIRE_NAUTILUS` is set.
//! `LIGHTER_TEST_NAUTILUS_LIB` names a specific library file and `LIGHTER_TEST_EXTENSION` a
//! specific extension build.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    host::main();
}

#[cfg(target_os = "linux")]
mod host {
    use std::ffi::{CStr, CString, OsStr, OsString, c_char, c_int, c_uint, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use lighter_ipc::{IpcServer, Mode, Request, Source};

    type GType = usize;
    type Gpointer = *mut c_void;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Abi {
        V3,
        V4,
    }

    #[repr(C)]
    struct GList {
        data: Gpointer,
        next: *mut GList,
        prev: *mut GList,
    }

    #[repr(C)]
    struct GTypeInfo {
        class_size: u16,
        base_init: Gpointer,
        base_finalize: Gpointer,
        class_init: Option<unsafe extern "C" fn(Gpointer, Gpointer)>,
        class_finalize: Gpointer,
        class_data: *const c_void,
        instance_size: u16,
        n_preallocs: u16,
        instance_init: Gpointer,
        value_table: *const c_void,
    }

    #[repr(C)]
    struct GInterfaceInfo {
        interface_init: Option<unsafe extern "C" fn(Gpointer, Gpointer)>,
        interface_finalize: Gpointer,
        interface_data: Gpointer,
    }

    #[repr(C)]
    struct GTypeQuery {
        type_: GType,
        type_name: *const c_char,
        class_size: c_uint,
        instance_size: c_uint,
    }

    #[repr(C)]
    struct MenuProviderInterface {
        g_iface: [GType; 2],
        get_file_items: Gpointer,
        get_background_items: Gpointer,
    }

    /// `NautilusFileInfoInterface` up to `get_activation_uri` (same in 3.x and 4.x).
    #[repr(C)]
    struct FileInfoInterface {
        g_iface: [GType; 2],
        is_gone: Gpointer,
        get_name: Gpointer,
        get_uri: Gpointer,
        get_parent_uri: Gpointer,
        get_uri_scheme: Gpointer,
        get_mime_type: Gpointer,
        is_mime_type: Gpointer,
        is_directory: Gpointer,
        add_emblem: Gpointer,
        get_string_attribute: Gpointer,
        add_string_attribute: Gpointer,
        invalidate_extension_info: Gpointer,
        get_activation_uri: Gpointer,
    }

    fn sym<T: Copy>(name: &CStr) -> T {
        // SAFETY: NUL-terminated name; RTLD_DEFAULT searches the global scope.
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        assert!(!symbol.is_null(), "{} is not available", name.to_string_lossy());
        assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
        // SAFETY: callers name T as the C prototype of `name`.
        unsafe { std::mem::transmute_copy(&symbol) }
    }

    struct Glib {
        g_free: unsafe extern "C" fn(Gpointer),
        g_strdup: unsafe extern "C" fn(*const c_char) -> *mut c_char,
        g_list_append: unsafe extern "C" fn(*mut GList, Gpointer) -> *mut GList,
        g_list_free: unsafe extern "C" fn(*mut GList),
        g_object_get_type: unsafe extern "C" fn() -> GType,
        g_type_module_get_type: unsafe extern "C" fn() -> GType,
        g_type_query: unsafe extern "C" fn(GType, *mut GTypeQuery),
        g_type_name: unsafe extern "C" fn(GType) -> *const c_char,
        g_type_register_static: unsafe extern "C" fn(GType, *const c_char, *const GTypeInfo, c_uint) -> GType,
        g_type_add_interface_static: unsafe extern "C" fn(GType, GType, *const GInterfaceInfo),
        g_type_interface_peek: unsafe extern "C" fn(Gpointer, GType) -> Gpointer,
        g_type_module_use: unsafe extern "C" fn(Gpointer) -> c_int,
        g_type_module_unuse: unsafe extern "C" fn(Gpointer),
        g_object_new_with_properties:
            unsafe extern "C" fn(GType, c_uint, *const *const c_char, *const c_void) -> Gpointer,
        g_object_unref: unsafe extern "C" fn(Gpointer),
        g_object_get: unsafe extern "C" fn(Gpointer, *const c_char, ...),
        g_object_get_data: unsafe extern "C" fn(Gpointer, *const c_char) -> Gpointer,
        g_object_set_data_full:
            unsafe extern "C" fn(Gpointer, *const c_char, Gpointer, Option<unsafe extern "C" fn(Gpointer)>),
        g_filename_to_uri: unsafe extern "C" fn(*const c_char, *const c_char, *mut Gpointer) -> *mut c_char,
        g_log_set_handler: unsafe extern "C" fn(
            *const c_char,
            c_int,
            unsafe extern "C" fn(*const c_char, c_int, *const c_char, Gpointer),
            Gpointer,
        ) -> c_uint,
        nautilus_file_info_get_type: unsafe extern "C" fn() -> GType,
        nautilus_menu_provider_get_type: unsafe extern "C" fn() -> GType,
        nautilus_menu_item_activate: unsafe extern "C" fn(Gpointer),
        nautilus_menu_get_items: unsafe extern "C" fn(Gpointer) -> *mut GList,
        nautilus_menu_item_list_free: unsafe extern "C" fn(*mut GList),
    }

    impl Glib {
        fn resolve() -> Self {
            Glib {
                g_free: sym(c"g_free"),
                g_strdup: sym(c"g_strdup"),
                g_list_append: sym(c"g_list_append"),
                g_list_free: sym(c"g_list_free"),
                g_object_get_type: sym(c"g_object_get_type"),
                g_type_module_get_type: sym(c"g_type_module_get_type"),
                g_type_query: sym(c"g_type_query"),
                g_type_name: sym(c"g_type_name"),
                g_type_register_static: sym(c"g_type_register_static"),
                g_type_add_interface_static: sym(c"g_type_add_interface_static"),
                g_type_interface_peek: sym(c"g_type_interface_peek"),
                g_type_module_use: sym(c"g_type_module_use"),
                g_type_module_unuse: sym(c"g_type_module_unuse"),
                g_object_new_with_properties: sym(c"g_object_new_with_properties"),
                g_object_unref: sym(c"g_object_unref"),
                g_object_get: sym(c"g_object_get"),
                g_object_get_data: sym(c"g_object_get_data"),
                g_object_set_data_full: sym(c"g_object_set_data_full"),
                g_filename_to_uri: sym(c"g_filename_to_uri"),
                g_log_set_handler: sym(c"g_log_set_handler"),
                nautilus_file_info_get_type: sym(c"nautilus_file_info_get_type"),
                nautilus_menu_provider_get_type: sym(c"nautilus_menu_provider_get_type"),
                nautilus_menu_item_activate: sym(c"nautilus_menu_item_activate"),
                nautilus_menu_get_items: sym(c"nautilus_menu_get_items"),
                nautilus_menu_item_list_free: sym(c"nautilus_menu_item_list_free"),
            }
        }
    }

    struct Extension {
        initialize: unsafe extern "C" fn(Gpointer),
        list_types: unsafe extern "C" fn(*mut *const GType, *mut c_int),
    }

    /// Set on machines that have Nautilus (CI), so a missing library fails instead of skipping.
    const REQUIRE: &str = "LIGHTER_TEST_REQUIRE_NAUTILUS";

    static GLIB: OnceLock<Glib> = OnceLock::new();
    static EXTENSION: OnceLock<Extension> = OnceLock::new();
    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static SIZES: OnceLock<(u16, u16)> = OnceLock::new();

    fn glib() -> &'static Glib {
        GLIB.get().expect("GLib resolved")
    }

    unsafe extern "C" fn module_load(module: Gpointer) -> c_int {
        // SAFETY: what NautilusModule's load does after g_module_open.
        unsafe { (EXTENSION.get().expect("extension loaded").initialize)(module) };
        1
    }

    unsafe extern "C" fn module_unload(_module: Gpointer) {}

    /// GTypeModuleClass: GObjectClass, then `load` and `unload`.
    unsafe extern "C" fn module_class_init(class: Gpointer, _data: Gpointer) {
        let object_class_size = SIZES.get().expect("sizes").0 as usize;
        // SAFETY: the class struct of a GTypeModule subclass, at least GTypeModuleClass in size.
        unsafe {
            let slots = class.cast::<u8>().add(object_class_size).cast::<Gpointer>();
            *slots = module_load as *const () as Gpointer;
            *slots.add(1) = module_unload as *const () as Gpointer;
        }
    }

    const URI_KEY: &CStr = c"test-uri";
    const ACTIVATION_KEY: &CStr = c"test-activation-uri";

    unsafe extern "C" fn file_get_uri(file: Gpointer) -> *mut c_char {
        let g = glib();
        // SAFETY: data set in make_file; g_strdup(NULL) is NULL.
        unsafe { (g.g_strdup)((g.g_object_get_data)(file, URI_KEY.as_ptr()).cast()) }
    }

    unsafe extern "C" fn file_get_activation_uri(file: Gpointer) -> *mut c_char {
        let g = glib();
        // SAFETY: as above; Nautilus falls back to the URI when there is no activation URI.
        unsafe {
            let activation = (g.g_object_get_data)(file, ACTIVATION_KEY.as_ptr());
            if activation.is_null() { file_get_uri(file) } else { (g.g_strdup)(activation.cast()) }
        }
    }

    unsafe extern "C" fn file_info_init(iface: Gpointer, _data: Gpointer) {
        // SAFETY: GObject passes NautilusFileInfoInterface.
        unsafe {
            let iface = &mut *iface.cast::<FileInfoInterface>();
            iface.get_uri = file_get_uri as *const () as Gpointer;
            iface.get_activation_uri = file_get_activation_uri as *const () as Gpointer;
        }
    }

    unsafe extern "C" fn log_handler(_domain: *const c_char, _level: c_int, message: *const c_char, _data: Gpointer) {
        // SAFETY: GLib passes a NUL-terminated message.
        let text = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
        LOG.lock().expect("log").push(text);
    }

    fn type_query(ty: GType) -> GTypeQuery {
        let mut query = GTypeQuery { type_: 0, type_name: ptr::null(), class_size: 0, instance_size: 0 };
        // SAFETY: valid type and out pointer.
        unsafe { (glib().g_type_query)(ty, &mut query) };
        query
    }

    fn new_object(ty: GType) -> Gpointer {
        // SAFETY: no properties.
        let object = unsafe { (glib().g_object_new_with_properties)(ty, 0, ptr::null(), ptr::null()) };
        assert!(!object.is_null());
        object
    }

    fn ref_count(object: Gpointer) -> u32 {
        // SAFETY: GObject { GTypeInstance (one pointer), guint ref_count, ... }.
        unsafe { ptr::read_volatile(object.cast::<u8>().add(size_of::<Gpointer>()).cast::<u32>()) }
    }

    fn file_uri(path: &[u8]) -> Vec<u8> {
        let g = glib();
        let path = CString::new(path).expect("path");
        // SAFETY: absolute path, no hostname, errors ignored (asserted non-null instead).
        unsafe {
            let uri = (g.g_filename_to_uri)(path.as_ptr(), ptr::null(), ptr::null_mut());
            assert!(!uri.is_null());
            let bytes = CStr::from_ptr(uri).to_bytes().to_vec();
            (g.g_free)(uri.cast());
            bytes
        }
    }

    struct Host {
        abi: Abi,
        provider: Gpointer,
        file_type: GType,
        files: Vec<Gpointer>,
    }

    struct Item {
        object: Gpointer,
        name: String,
        label: String,
        children: Vec<Item>,
        children_list: *mut GList,
    }

    fn take_string(ptr: *mut c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: a g_malloc'ed string handed to us by g_object_get.
        unsafe {
            let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            (glib().g_free)(ptr.cast());
            text
        }
    }

    fn describe(object: Gpointer) -> Item {
        let g = glib();
        let (mut name, mut label, mut menu) =
            (ptr::null_mut::<c_char>(), ptr::null_mut::<c_char>(), ptr::null_mut::<c_void>());
        // SAFETY: g_object_get with three (name, out pointer) pairs and the NULL terminator.
        unsafe {
            (g.g_object_get)(
                object,
                c"name".as_ptr(),
                &mut name as *mut *mut c_char,
                c"label".as_ptr(),
                &mut label as *mut *mut c_char,
                c"menu".as_ptr(),
                &mut menu as *mut Gpointer,
                ptr::null::<c_char>(),
            )
        };
        let (mut children, mut children_list) = (Vec::new(), ptr::null_mut());
        if !menu.is_null() {
            // SAFETY: a NautilusMenu; the returned list holds a reference per item.
            unsafe {
                children_list = (g.nautilus_menu_get_items)(menu);
                children = list_to_vec(children_list).into_iter().map(describe).collect();
                (g.g_object_unref)(menu);
            }
        }
        Item { object, name: take_string(name), label: take_string(label), children, children_list }
    }

    fn list_to_vec(list: *mut GList) -> Vec<Gpointer> {
        let mut out = Vec::new();
        let mut node = list;
        while !node.is_null() {
            // SAFETY: a valid GList.
            unsafe {
                out.push((*node).data);
                node = (*node).next;
            }
        }
        out
    }

    impl Host {
        fn file(&mut self, uri: Option<&[u8]>, activation: Option<&[u8]>) -> Gpointer {
            let g = glib();
            let file = new_object(self.file_type);
            for (key, value) in [(URI_KEY, uri), (ACTIVATION_KEY, activation)] {
                if let Some(value) = value {
                    let value = CString::new(value).expect("uri");
                    // SAFETY: a copy owned by the object, freed with g_free.
                    unsafe {
                        (g.g_object_set_data_full)(
                            file,
                            key.as_ptr(),
                            (g.g_strdup)(value.as_ptr()).cast(),
                            Some(g.g_free),
                        )
                    };
                }
            }
            self.files.push(file);
            file
        }

        /// Calls the provider's vfunc with the host's ABI, like nautilus_menu_provider_get_file_items.
        fn menu_items(&self, files: &[Gpointer]) -> Vec<Item> {
            let g = glib();
            // SAFETY: GLib list and vtable calls with the prototypes of the loaded ABI.
            unsafe {
                let mut list = ptr::null_mut();
                for &file in files {
                    list = (g.g_list_append)(list, file);
                }
                let class = *self.provider.cast::<Gpointer>();
                let iface = (g.g_type_interface_peek)(class, (g.nautilus_menu_provider_get_type)());
                assert!(!iface.is_null(), "the provider does not implement NautilusMenuProvider");
                let vfunc = (*iface.cast::<MenuProviderInterface>()).get_file_items;
                assert!(!vfunc.is_null(), "get_file_items is not set");
                let items = match self.abi {
                    Abi::V4 => {
                        let f: unsafe extern "C" fn(Gpointer, *mut GList) -> *mut GList = std::mem::transmute(vfunc);
                        f(self.provider, list)
                    }
                    Abi::V3 => {
                        let f: unsafe extern "C" fn(Gpointer, Gpointer, *mut GList) -> *mut GList =
                            std::mem::transmute(vfunc);
                        f(self.provider, ptr::null_mut(), list)
                    }
                };
                (g.g_list_free)(list);
                let objects = list_to_vec(items);
                (g.g_list_free)(items);
                objects.into_iter().map(describe).collect()
            }
        }

        fn release(&self, items: Vec<Item>) {
            let g = glib();
            for item in items {
                if !item.children_list.is_null() {
                    // SAFETY: the list nautilus_menu_get_items returned.
                    unsafe { (g.nautilus_menu_item_list_free)(item.children_list) };
                }
                // SAFETY: the reference get_file_items transferred to us.
                unsafe { (g.g_object_unref)(item.object) };
            }
        }

        fn assert_files_released(&self, what: &str) {
            for &file in &self.files {
                assert_eq!(ref_count(file), 1, "{what}: a menu still references a file");
            }
        }
    }

    fn activate(item: &Item) {
        // SAFETY: a live NautilusMenuItem.
        unsafe { (glib().nautilus_menu_item_activate)(item.object) };
    }

    fn wait_for_log(needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(line) = LOG.lock().expect("log").iter().find(|l| l.contains(needle)) {
                return line.clone();
            }
            assert!(Instant::now() < deadline, "no log line containing {needle:?}; got {:?}", LOG.lock().expect("log"));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_file(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && text.ends_with("END\n")
            {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "{} was not written; log: {:?}",
                path.display(),
                LOG.lock().expect("log")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn check(name: &str, f: impl FnOnce()) {
        f();
        println!("ok  {name}");
    }

    fn load_nautilus_library() -> Option<(Abi, String)> {
        let candidates: Vec<OsString> = match std::env::var_os("LIGHTER_TEST_NAUTILUS_LIB") {
            Some(path) => vec![path],
            None => vec!["libnautilus-extension.so.4".into(), "libnautilus-extension.so.1".into()],
        };
        for candidate in candidates {
            let c = CString::new(candidate.as_bytes()).expect("library name");
            // SAFETY: loads the library globally, as Nautilus's own linkage would.
            let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if handle.is_null() {
                continue;
            }
            // SAFETY: NOLOAD only probes.
            let v4 =
                !unsafe { libc::dlopen(c"libnautilus-extension.so.4".as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) }
                    .is_null();
            return Some((if v4 { Abi::V4 } else { Abi::V3 }, candidate.to_string_lossy().into_owned()));
        }
        None
    }

    fn extension_path() -> PathBuf {
        if let Some(path) = std::env::var_os("LIGHTER_TEST_EXTENSION") {
            return path.into();
        }
        let exe = std::env::current_exe().expect("test executable");
        // target/<profile>/deps/nautilus_host-<hash> -> target/<profile>/libnautilus_lighter.so
        let profile_dir = exe.parent().and_then(Path::parent).expect("target profile directory");
        profile_dir.join("libnautilus_lighter.so")
    }

    fn load_extension(path: &Path) {
        let c = CString::new(path.as_os_str().as_bytes()).expect("path");
        // SAFETY: what g_module_open (G_MODULE_BIND_LAZY | G_MODULE_BIND_LOCAL) does.
        let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        assert!(!handle.is_null(), "cannot load {}", path.display());
        let get = |name: &CStr| {
            // SAFETY: live handle, NUL-terminated name.
            let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
            assert!(!symbol.is_null(), "{} does not export {}", path.display(), name.to_string_lossy());
            symbol
        };
        let _shutdown = get(c"nautilus_module_shutdown");
        // SAFETY: the extension's documented prototypes.
        let extension = unsafe {
            Extension {
                initialize: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Gpointer)>(get(
                    c"nautilus_module_initialize",
                )),
                list_types: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut *const GType, *mut c_int)>(
                    get(c"nautilus_module_list_types"),
                ),
            }
        };
        assert!(EXTENSION.set(extension).is_ok());
    }

    struct Dirs {
        _root: tempfile::TempDir,
        run: PathBuf,
        config: PathBuf,
        bin: PathBuf,
        tmp: PathBuf,
        files: PathBuf,
    }

    fn dirs() -> Dirs {
        let root = tempfile::Builder::new().prefix("nautilus-host-").tempdir().expect("temp dir");
        let sub = |name: &str| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).expect("mkdir");
            dir
        };
        let dirs = Dirs {
            run: sub("run"),
            config: sub("config"),
            bin: sub("bin"),
            tmp: sub("tmp"),
            files: sub("files"),
            _root: root,
        };
        std::fs::set_permissions(&dirs.run, std::fs::Permissions::from_mode(0o700)).expect("chmod run");
        dirs
    }

    fn write_stub(dirs: &Dirs) -> PathBuf {
        let report = dirs.tmp.join("cli-report");
        let script = format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\n{{ printf '%s\\n' \"$@\"; echo \"ppid:$(cut -d' ' -f4 /proc/$$/stat)\"; echo ---; cat \"$2\"; echo END; }} > '{0}.part'\nmv '{0}.part' '{0}'\n",
            report.display()
        );
        let stub = dirs.bin.join("lighter");
        std::fs::write(&stub, script).expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
        report
    }

    fn set_config(dirs: &Dirs, text: &str) {
        // Replaced, as lighter-core saves it.
        let next = dirs.config.join("config.toml.next");
        std::fs::write(&next, text).expect("write config");
        std::fs::rename(&next, dirs.config.join("config.toml")).expect("replace config");
    }

    fn batch_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("read tmp")
            .map(|e| e.expect("entry").path())
            .filter(|p| lighter_ipc::list_file::is_batch_file(p))
            .collect()
    }

    pub fn main() {
        let Some((abi, library)) = load_nautilus_library() else {
            if std::env::var_os(REQUIRE).is_some() {
                eprintln!("{REQUIRE} is set, but no libnautilus-extension.so.4 or .so.1 can be loaded");
                std::process::exit(1);
            }
            println!("skipped: no libnautilus-extension.so.4 or .so.1 (install Nautilus to run this test)");
            return;
        };
        let extension = extension_path();
        println!("host: {library} ({abi:?}), extension: {}", extension.display());

        // The environment the extension reads, set while this process is still single-threaded.
        let dirs = dirs();
        // SAFETY: no other thread exists yet.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &dirs.run);
            std::env::set_var("LIGHTER_CONFIG_DIR", &dirs.config);
            std::env::set_var("PATH", &dirs.bin);
            std::env::set_var("TMPDIR", &dirs.tmp);
        }

        assert!(GLIB.set(Glib::resolve()).is_ok());
        let g = glib();
        load_extension(&extension);
        // SAFETY: GLib calls with their C prototypes.
        unsafe { (g.g_log_set_handler)(c"Lighter".as_ptr(), 0xFC, log_handler, ptr::null_mut()) };

        // A GTypeModule subclass standing in for NautilusModule.
        let object = type_query(unsafe { (g.g_object_get_type)() });
        let module_query = type_query(unsafe { (g.g_type_module_get_type)() });
        SIZES.set((object.class_size as u16, object.instance_size as u16)).expect("sizes");
        let module_info = GTypeInfo {
            class_size: module_query.class_size as u16,
            base_init: ptr::null_mut(),
            base_finalize: ptr::null_mut(),
            class_init: Some(module_class_init),
            class_finalize: ptr::null_mut(),
            class_data: ptr::null(),
            instance_size: module_query.instance_size as u16,
            n_preallocs: 0,
            instance_init: ptr::null_mut(),
            value_table: ptr::null(),
        };
        let file_info = GTypeInfo {
            class_size: object.class_size as u16,
            instance_size: object.instance_size as u16,
            class_init: None,
            ..module_info
        };
        // SAFETY (block): GObject type system calls with valid infos.
        let (module_type, file_type) = unsafe {
            let module_type = (g.g_type_register_static)(
                (g.g_type_module_get_type)(),
                c"LighterTestModule".as_ptr(),
                &module_info,
                0,
            );
            let file_type =
                (g.g_type_register_static)((g.g_object_get_type)(), c"LighterTestFileInfo".as_ptr(), &file_info, 0);
            let iface = GInterfaceInfo {
                interface_init: Some(file_info_init),
                interface_finalize: ptr::null_mut(),
                interface_data: ptr::null_mut(),
            };
            (g.g_type_add_interface_static)(file_type, (g.nautilus_file_info_get_type)(), &iface);
            (module_type, file_type)
        };

        let module = new_object(module_type);
        let mut provider_type = 0;
        check("the module registers one LighterMenuProvider type", || {
            // SAFETY: as NautilusModule: use (load + initialize), list the types, instantiate.
            unsafe {
                assert_eq!((g.g_type_module_use)(module), 1);
                let mut types: *const GType = ptr::null();
                let mut count: c_int = -1;
                (EXTENSION.get().expect("extension").list_types)(&mut types, &mut count);
                assert_eq!(count, 1);
                provider_type = *types;
                assert_eq!(CStr::from_ptr((g.g_type_name)(provider_type)), c"LighterMenuProvider");
            }
        });
        let provider = new_object(provider_type);
        // SAFETY: the provider instance keeps the module in use from here on.
        unsafe { (g.g_type_module_unuse)(module) };

        let mut host = Host { abi, provider, file_type, files: Vec::new() };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let report = write_stub(&dirs);

        // Names GLib writes escaped in URIs: a space, a '#', a '%', a newline, non-UTF-8 bytes.
        let names: [&[u8]; 4] = [b"Holiday photo #1.png", b"100% done.pdf", b"line\nbreak.txt", b"caf\xE9.tiff"];
        let local_paths: Vec<PathBuf> =
            names.iter().map(|n| dirs.files.join(OsStr::from_bytes(n))).chain([dirs.files.clone()]).collect();
        let local: Vec<Gpointer> = local_paths
            .iter()
            .map(|p| file_uri(p.as_os_str().as_bytes()))
            .map(|uri| host.file(Some(&uri), None))
            .collect();
        let recent_target = dirs.files.join("from recent.jpg");
        let recent = host.file(Some(b"recent:///3c2a7e"), Some(&file_uri(recent_target.as_os_str().as_bytes())));
        let sftp = host.file(Some(b"sftp://example.org/home/ana/a.png"), None);
        let trash = host.file(Some(b"trash:///a.png"), None);
        let other_host = host.file(Some(b"file://nas/share/a.png"), None);

        check("a selection with nothing local shows no entry", || {
            let items = host.menu_items(&[sftp, trash, other_host]);
            assert!(items.is_empty());
            host.assert_files_released("no entry");
        });

        let mut selection = local.clone();
        selection.extend([sftp, recent, trash, other_host]);
        let mut expected = local_paths.clone();
        expected.push(recent_target.clone());

        let mut server = runtime
            .block_on(async { IpcServer::try_bind() })
            .expect("bind the test instance")
            .expect("the test endpoint is free");
        let receive = |server: &mut IpcServer| {
            let received = runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(10), server.recv()).await })
                .expect("the extension sent nothing")
                .expect("server stopped");
            let (request, responder) = received;
            responder.ack(1);
            request
        };

        check("default menu: one Make Lighter entry that sends the local items, instant", || {
            let items = host.menu_items(&selection);
            assert_eq!(items.len(), 1);
            assert_eq!((items[0].name.as_str(), items[0].label.as_str()), ("Lighter::MakeLighter", "Make Lighter"));
            assert!(items[0].children.is_empty());
            activate(&items[0]);
            let request = receive(&mut server);
            assert_eq!(
                request,
                Request::Open {
                    mode: Some(Mode::Instant),
                    source: Source::Shell,
                    action: None,
                    paths: expected.clone(),
                }
            );
            wait_for_log("items handed to the running instance");
            host.release(items);
            host.assert_files_released("single entry");
        });

        check("shell mode = slab: Make Lighter opens the slab", || {
            set_config(&dirs, "[shell]\nmode = \"slab\"\n");
            let items = host.menu_items(&local);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].label, "Make Lighter");
            activate(&items[0]);
            let Request::Open { mode, .. } = receive(&mut server) else { panic!("expected open") };
            assert_eq!(mode, Some(Mode::Slab));
            host.release(items);
            host.assert_files_released("slab mode");
        });

        check("submenu = true: Lighter ▸ three entries, each with its mode", || {
            set_config(&dirs, "[shell]\nsubmenu = true\n");
            let items = host.menu_items(&selection);
            assert_eq!(items.len(), 1);
            assert_eq!((items[0].name.as_str(), items[0].label.as_str()), ("Lighter::Menu", "Lighter"));
            let labels: Vec<&str> = items[0].children.iter().map(|c| c.label.as_str()).collect();
            assert_eq!(labels, ["Make Lighter", "Make Lighter (Aggressive)", "Open in Lighter…"]);
            for (child, mode) in items[0].children.iter().zip([Mode::Instant, Mode::Aggressive, Mode::Slab]) {
                activate(child);
                let Request::Open { mode: sent, source, action, paths } = receive(&mut server) else {
                    panic!("expected open")
                };
                assert_eq!((sent, source, action), (Some(mode), Source::Shell, None));
                assert_eq!(paths, expected);
            }
            // Nautilus never releases submenu items (NautilusMenu drops its list without
            // unreferencing them); the selection must still be released with the parent.
            host.release(items);
            host.assert_files_released("submenu");
        });

        runtime.block_on(server.shutdown());
        set_config(&dirs, "[shell]\n");

        check("no instance: one detached lighter --from-list process, no zombie", || {
            let items = host.menu_items(&selection);
            activate(&items[0]);
            let text = wait_for_file(&report);
            let (head, listed) = text.split_once("---\n").expect("report separator");
            let head: Vec<&str> = head.lines().collect();
            assert_eq!(head.len(), 5, "{head:?}");
            assert_eq!((head[0], head[2], head[3]), ("--from-list", "--mode", "instant"));
            let list = PathBuf::from(head[1]);
            assert_eq!(list.parent(), Some(dirs.tmp.as_path()));
            assert!(lighter_ipc::list_file::is_batch_file(&list));
            assert_eq!(lighter_ipc::list_file::read(&list).expect("list").paths, expected);
            assert!(listed.contains("Holiday photo #1.png"), "{listed}");
            let ppid: u32 = head[4].strip_prefix("ppid:").expect("ppid").parse().expect("ppid number");
            assert_ne!(ppid, std::process::id(), "the batch process must not be a child of the file manager");
            wait_for_log("handed to a new lighter --from-list process");
            // SAFETY: WNOHANG with a null status pointer.
            let reaped = unsafe { libc::waitpid(-1, ptr::null_mut(), libc::WNOHANG) };
            let errno = std::io::Error::last_os_error().raw_os_error();
            assert_eq!((reaped, errno), (-1, Some(libc::ECHILD)), "a child of the file manager was left behind");
            std::fs::remove_file(&list).expect("remove list");
            host.release(items);
            host.assert_files_released("batch");
        });

        check("no lighter anywhere: the failure is logged and no list file is left", || {
            std::fs::remove_file(dirs.bin.join("lighter")).expect("remove stub");
            let items = host.menu_items(&local);
            activate(&items[0]);
            let line = wait_for_log("The lighter command is missing");
            assert_eq!(
                line,
                "Make Lighter (instant): The lighter command is missing. Reinstall Lighter, then try again."
            );
            assert!(batch_files(&dirs.tmp).is_empty(), "{:?}", batch_files(&dirs.tmp));
            host.release(items);
            host.assert_files_released("missing CLI");
        });

        check("initializing again (module reload) keeps one working type", || {
            // SAFETY: as NautilusModule's load after an unload.
            unsafe {
                (EXTENSION.get().expect("extension").initialize)(module);
                let mut types: *const GType = ptr::null();
                let mut count: c_int = -1;
                (EXTENSION.get().expect("extension").list_types)(&mut types, &mut count);
                assert_eq!((count, *types), (1, provider_type));
            }
            assert_eq!(host.menu_items(&[sftp]).len(), 0);
        });

        // SAFETY: last references of this test.
        unsafe {
            for &file in &host.files {
                (g.g_object_unref)(file);
            }
            (g.g_object_unref)(host.provider);
        }
        host.files.clear();
        println!("all host checks passed ({abi:?})");
    }
}
