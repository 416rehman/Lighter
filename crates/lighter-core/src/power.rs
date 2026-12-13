//! Battery detection for Eco mode: Windows `GetSystemPowerStatus`, Linux
//! `/sys/class/power_supply`, macOS IOKit power sources.

/// Where the machine draws power from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerSource {
    /// Mains power, or a machine without a battery.
    Ac,
    Battery,
    /// The OS did not say; treated like AC so Eco mode never throttles by mistake.
    Unknown,
}

impl PowerSource {
    pub fn on_battery(self) -> bool {
        self == PowerSource::Battery
    }
}

/// Reads the current power source. Cheap (one syscall or a few small sysfs reads).
pub fn power_source() -> PowerSource {
    imp::power_source()
}

#[cfg(windows)]
mod imp {
    use super::PowerSource;
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    pub(super) fn power_source() -> PowerSource {
        // SAFETY: SYSTEM_POWER_STATUS is plain data; zeroed is a valid initial value.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: `status` is a valid, writable SYSTEM_POWER_STATUS.
        if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
            return PowerSource::Unknown;
        }
        // BatteryFlag 128 = no system battery.
        match (status.ACLineStatus, status.BatteryFlag) {
            (_, 128) => PowerSource::Ac,
            (1, _) => PowerSource::Ac,
            (0, _) => PowerSource::Battery,
            _ => PowerSource::Unknown,
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::PowerSource;
    use std::path::Path;

    pub(super) fn power_source() -> PowerSource {
        from_sysfs(Path::new("/sys/class/power_supply"))
    }

    fn read(path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
    }

    /// Any online mains/USB supply means AC; otherwise a discharging battery means battery.
    pub(crate) fn from_sysfs(root: &Path) -> PowerSource {
        let Ok(entries) = std::fs::read_dir(root) else { return PowerSource::Unknown };
        let mut saw_battery = false;
        let mut discharging = false;
        for entry in entries.flatten() {
            let dir = entry.path();
            match read(&dir.join("type")).as_deref() {
                Some("Mains") | Some("USB") | Some("USB_C") | Some("USB_PD") => {
                    if read(&dir.join("online")).as_deref() == Some("1") {
                        return PowerSource::Ac;
                    }
                }
                Some("Battery") => {
                    // Peripheral batteries (mice, headsets) report scope "Device".
                    if read(&dir.join("scope")).as_deref() == Some("Device") {
                        continue;
                    }
                    saw_battery = true;
                    if read(&dir.join("status")).as_deref() == Some("Discharging") {
                        discharging = true;
                    }
                }
                _ => {}
            }
        }
        match (saw_battery, discharging) {
            (true, true) => PowerSource::Battery,
            _ => PowerSource::Ac,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            for (f, v) in files {
                std::fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
        }

        #[test]
        fn sysfs_layouts() {
            let t = tempfile::tempdir().unwrap();
            supply(t.path(), "BAT0", &[("type", "Battery"), ("status", "Discharging")]);
            supply(t.path(), "AC", &[("type", "Mains"), ("online", "0")]);
            supply(t.path(), "hid-mouse", &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")]);
            assert_eq!(from_sysfs(t.path()), PowerSource::Battery);
            supply(t.path(), "AC", &[("type", "Mains"), ("online", "1")]);
            assert_eq!(from_sysfs(t.path()), PowerSource::Ac);
            let desktop = tempfile::tempdir().unwrap();
            assert_eq!(from_sysfs(desktop.path()), PowerSource::Ac);
            assert_eq!(from_sysfs(&desktop.path().join("missing")), PowerSource::Unknown);
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::PowerSource;
    use std::ffi::{CStr, c_char, c_void};

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFStringRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFStringGetCString(s: CFStringRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    }

    pub(super) fn power_source() -> PowerSource {
        // SAFETY: IOPSCopyPowerSourcesInfo has no preconditions; it returns an owned CF object or
        // NULL.
        let snapshot = unsafe { IOPSCopyPowerSourcesInfo() };
        if snapshot.is_null() {
            return PowerSource::Unknown;
        }
        // SAFETY: `snapshot` is a valid power-sources blob; the returned string follows the Get
        // rule (not owned) and lives as long as `snapshot`.
        let kind = unsafe { IOPSGetProvidingPowerSourceType(snapshot) };
        let mut buf = [0 as c_char; 64];
        let ok = !kind.is_null()
            // SAFETY: `kind` is a CFString; `buf` is writable for its full length.
            && unsafe { CFStringGetCString(kind, buf.as_mut_ptr(), buf.len() as isize, K_CF_STRING_ENCODING_UTF8) } != 0;
        let result = if ok {
            // SAFETY: CFStringGetCString wrote a NUL-terminated string into `buf`.
            match unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes() {
                b"Battery Power" => PowerSource::Battery,
                b"AC Power" | b"UPS Power" => PowerSource::Ac,
                _ => PowerSource::Unknown,
            }
        } else {
            PowerSource::Unknown
        };
        // SAFETY: `snapshot` came from a Copy function, so we own one reference.
        unsafe { CFRelease(snapshot) };
        result
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_this_machine() {
        // Whatever the machine is, the call must succeed quickly and return a variant.
        let t = std::time::Instant::now();
        let p = super::power_source();
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        let _ = p.on_battery();
    }
}
