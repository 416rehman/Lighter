//! `lighter update`: Lighter never connects to the network, so it never updates itself. This
//! prints, offline, how to update the installation this `lighter` belongs to: the release page,
//! the file to download and the command that installs it, chosen by the channel recorded at
//! install time:
//!
//! - Windows MSI: `Software\Lighter\Install` (`Dir`, `Scope`, `Channel`) under HKCU or HKLM,
//!   when `Dir` is this executable's folder. `Channel` is `msi`, or `gpo`, `intune`, `sccm` for
//!   deployments IT manages.
//! - Everything else: a `channel` file next to the executable (`zip`, `tar`, `deb`, `rpm`,
//!   `oci`), or in `Contents/Resources` of the app bundle (`dmg`). Without one, an executable
//!   inside `Lighter.app` came from the disk image, and one run from an AppImage is that AppImage.

use std::path::{Path, PathBuf};

use crate::Exit;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// Stands for the newest release in file names: it cannot be known offline.
const NEXT: &str = "<version>";

pub fn run() -> Exit {
    match Installation::detect() {
        Ok(installation) => {
            println!("{}", instructions(&installation).trim_end());
            Exit::Ok
        }
        Err(e) => crate::fail(e),
    }
}

/// How Lighter was installed (`LIGHTER_CHANNEL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    Msi,
    Zip,
    Gpo,
    Intune,
    Sccm,
    Dmg,
    Tar,
    Deb,
    Rpm,
    AppImage,
    Oci,
}

impl Channel {
    fn parse(text: &str) -> Option<Channel> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "msi" => Channel::Msi,
            "zip" => Channel::Zip,
            "gpo" => Channel::Gpo,
            "intune" => Channel::Intune,
            "sccm" => Channel::Sccm,
            "dmg" => Channel::Dmg,
            "tar" => Channel::Tar,
            "deb" => Channel::Deb,
            "rpm" => Channel::Rpm,
            "appimage" => Channel::AppImage,
            "oci" => Channel::Oci,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Os {
    Windows,
    Macos,
    Linux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arch {
    X86_64,
    Aarch64,
}

/// What installs a downloaded `.rpm` here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpmTool {
    Dnf,
    Zypper,
    Rpm,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Installation {
    channel: Option<Channel>,
    os: Os,
    /// The machine's own architecture, which the download should match (an x64 Lighter emulated
    /// on Windows on Arm is replaced by the arm64 MSI).
    arch: Arch,
    /// The folder holding this `lighter`.
    dir: PathBuf,
    /// A Windows MSI installed for all users.
    machine: bool,
    /// The `.app` bundle, for the disk image.
    bundle: Option<PathBuf>,
    /// The AppImage file this runs from.
    appimage: Option<PathBuf>,
    rpm_tool: RpmTool,
}

impl Installation {
    fn detect() -> Result<Installation, String> {
        let exe = crate::shell::exe_path()?;
        let dir = exe.parent().ok_or("lighter has no parent folder")?.to_path_buf();
        let bundle = exe.ancestors().find(|a| a.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf);
        let appimage = appimage(&exe);
        let mut machine = false;
        let recorded = msi_record(&dir).map(|(channel, all_users)| {
            machine = all_users;
            channel
        });
        let channel = appimage
            .as_ref()
            .map(|_| Channel::AppImage)
            .or(recorded)
            .or_else(|| channel_file(&dir.join("channel")))
            .or_else(|| bundle.as_ref().and_then(|b| channel_file(&b.join("Contents/Resources/channel"))))
            .or(bundle.as_ref().map(|_| Channel::Dmg));
        Ok(Installation {
            channel,
            os: if cfg!(windows) {
                Os::Windows
            } else if cfg!(target_os = "macos") {
                Os::Macos
            } else {
                Os::Linux
            },
            arch: native_arch(),
            dir,
            machine,
            bundle,
            appimage,
            rpm_tool: rpm_tool(),
        })
    }
}

fn channel_file(path: &Path) -> Option<Channel> {
    std::fs::read_to_string(path).ok().as_deref().and_then(Channel::parse)
}

#[cfg(target_os = "linux")]
fn appimage(exe: &Path) -> Option<PathBuf> {
    crate::shell::appimage_of(exe, std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"))
}

#[cfg(not(target_os = "linux"))]
fn appimage(_exe: &Path) -> Option<PathBuf> {
    None
}

fn rpm_tool() -> RpmTool {
    let on_path = |name: &str| {
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
    };
    if on_path("dnf") || on_path("dnf5") {
        RpmTool::Dnf
    } else if on_path("zypper") {
        RpmTool::Zypper
    } else {
        RpmTool::Rpm
    }
}

#[cfg(windows)]
fn native_arch() -> Arch {
    use windows::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_ARM64};
    use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE::default();
    // SAFETY: the pseudo handle of this process and two valid out-pointers.
    let known = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) }.is_ok();
    if known && native == IMAGE_FILE_MACHINE_ARM64 { Arch::Aarch64 } else { compiled_arch() }
}

#[cfg(not(windows))]
fn native_arch() -> Arch {
    compiled_arch()
}

fn compiled_arch() -> Arch {
    if cfg!(target_arch = "aarch64") { Arch::Aarch64 } else { Arch::X86_64 }
}

/// The MSI's record for this folder: its channel and whether it is per machine.
#[cfg(windows)]
fn msi_record(dir: &Path) -> Option<(Channel, bool)> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let same = |recorded: &str| {
        let normalize = |p: &str| p.trim_end_matches(['\\', '/']).to_lowercase();
        normalize(recorded) == normalize(&dir.to_string_lossy())
    };
    for (root, machine_root) in [(HKEY_CURRENT_USER, false), (HKEY_LOCAL_MACHINE, true)] {
        let Some(recorded) = registry::read(root, r"Software\Lighter\Install", "Dir") else { continue };
        if !same(&recorded) {
            continue;
        }
        let channel = registry::read(root, r"Software\Lighter\Install", "Channel").and_then(|c| Channel::parse(&c));
        let scope = registry::read(root, r"Software\Lighter\Install", "Scope");
        let machine = scope.as_deref().map_or(machine_root, |s| s.eq_ignore_ascii_case("machine"));
        return Some((channel.unwrap_or(Channel::Msi), machine));
    }
    None
}

#[cfg(not(windows))]
fn msi_record(_dir: &Path) -> Option<(Channel, bool)> {
    None
}

#[cfg(windows)]
mod registry {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY, RRF_RT_REG_SZ, RegGetValueW};
    use windows_core::HSTRING;

    /// A REG_SZ value, if present.
    pub fn read(root: HKEY, subkey: &str, name: &str) -> Option<String> {
        let (subkey, name) = (HSTRING::from(subkey), HSTRING::from(name));
        let mut len = 0u32;
        // SAFETY: a size query, then a read into a buffer of that size.
        unsafe {
            if RegGetValueW(root, &subkey, &name, RRF_RT_REG_SZ, None, None, Some(&mut len)) != ERROR_SUCCESS {
                return None;
            }
            let mut buf = vec![0u16; (len as usize).div_ceil(2)];
            if RegGetValueW(root, &subkey, &name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len))
                != ERROR_SUCCESS
            {
                return None;
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }
}

/// The release asset for this installation, with `<version>` for
/// the version.
fn asset(channel: Channel, os: Os, arch: Arch) -> Option<String> {
    let (win, debian, gnu) = match arch {
        Arch::X86_64 => ("x64", "amd64", "x86_64"),
        Arch::Aarch64 => ("arm64", "arm64", "aarch64"),
    };
    Some(match channel {
        Channel::Msi => format!("Lighter-{NEXT}-{win}.msi"),
        Channel::Zip => format!("Lighter-{NEXT}-{win}-portable.zip"),
        Channel::Dmg => format!("Lighter-{NEXT}-universal.dmg"),
        Channel::Tar if os == Os::Macos => format!("lighter-{NEXT}-macos-universal.tar.xz"),
        Channel::Tar => format!("lighter-{NEXT}-linux-{gnu}.tar.xz"),
        Channel::Deb => format!("lighter-app_{NEXT}-1_{debian}.deb"),
        Channel::Rpm => format!("lighter-app-{NEXT}-1.{gnu}.rpm"),
        Channel::AppImage => format!("Lighter-{NEXT}-{gnu}.AppImage"),
        Channel::Oci => format!("lighter-{NEXT}-oci-{debian}.tar"),
        Channel::Gpo | Channel::Intune | Channel::Sccm => return None,
    })
}

/// What `lighter update` prints.
fn instructions(i: &Installation) -> String {
    let page = format!("{REPOSITORY}/releases/latest");
    let dir = i.dir.display();
    let mut out = String::new();
    let how = match i.channel {
        Some(Channel::Msi) if i.machine => "for all users with the Windows installer (MSI)".to_owned(),
        Some(Channel::Msi) => "for your account with the Windows installer (MSI)".to_owned(),
        Some(Channel::Gpo) => "on this PC by your organization, through Group Policy".to_owned(),
        Some(Channel::Intune) => "on this PC by your organization, through Microsoft Intune".to_owned(),
        Some(Channel::Sccm) => "on this PC by your organization, through Configuration Manager".to_owned(),
        Some(Channel::Zip) => format!("from the portable zip, in {dir}"),
        Some(Channel::Dmg) => match &i.bundle {
            Some(bundle) => format!("from the disk image, as {}", bundle.display()),
            None => "from the disk image".to_owned(),
        },
        Some(Channel::Tar) => format!("from the tarball, in {dir}"),
        Some(Channel::Deb) => "from the .deb package (lighter-app)".to_owned(),
        Some(Channel::Rpm) => "from the .rpm package (lighter-app)".to_owned(),
        Some(Channel::AppImage) => match &i.appimage {
            Some(file) => format!("as the AppImage {}", file.display()),
            None => "as an AppImage".to_owned(),
        },
        Some(Channel::Oci) => format!("from the container image localhost/lighter:{VERSION}"),
        None => format!("from {dir}, which has no record of a release install"),
    };
    out.push_str(&format!("Lighter {VERSION}, installed {how}.\n"));
    out.push_str("Lighter never checks for updates or downloads anything itself.\n\n");

    let Some(channel) = i.channel else {
        let how = match i.os {
            Os::Linux => {
                "with your distribution's package manager, or for a build from source, `git pull` and build again"
            }
            Os::Windows | Os::Macos => "for a build from source, `git pull` and build again",
        };
        out.push_str(&format!("Update it the way it was installed: {how}.\nRelease downloads: {page}\n"));
        return out;
    };
    let Some(file) = asset(channel, i.os, i.arch) else {
        out.push_str(&format!(
            "Your IT department deploys Lighter and its updates on this PC; ask them for a newer version.\n\
             Releases: {page}\n"
        ));
        return out;
    };
    let unpacked = file.trim_end_matches(".tar.xz");
    out.push_str("To update:\n");
    out.push_str(&format!("  1. Download {file} from {page}\n"));
    let steps: Vec<String> = match channel {
        Channel::Msi if i.machine => vec![format!(
            "From an administrator command prompt in the download folder, run:\n       msiexec /i {file} ALLUSERS=1\n     It replaces this version for every user and keeps everyone's settings."
        )],
        Channel::Msi => vec!["Open it. It replaces this version and keeps your settings.".to_owned()],
        Channel::Zip => vec![
            format!("Unblock it: right-click it, Properties, Unblock (or `Unblock-File .\\{file}`)."),
            "Extract it to a new folder and run `lighter shell install` in that folder.".to_owned(),
            format!(
                "Remove the old copy (the Lighter files in {dir}). If Windows says a file is in use, \
                 remove it after you next sign in."
            ),
        ],
        Channel::Dmg => vec![
            format!(
                "Open it and drag Lighter to {}, replacing this copy.",
                i.bundle
                    .as_deref()
                    .and_then(Path::parent)
                    .map_or("Applications".to_owned(), |p| p.display().to_string())
            ),
            "Open Lighter. macOS asks once for each new download: System Settings, Privacy & Security, Open Anyway."
                .to_owned(),
        ],
        Channel::Tar if i.os == Os::Macos => vec![
            format!(
                "Download it with curl so macOS does not quarantine it:\n       curl -LO {REPOSITORY}/releases/download/v{NEXT}/{file}"
            ),
            format!("tar -xf {file}, then run ./{unpacked}/lighter shell install"),
            format!("Remove the old copy (the Lighter files in {dir}) and point any link to it at the new one."),
        ],
        Channel::Tar => vec![
            format!("tar -xf {file}, then run ./{unpacked}/lighter shell install"),
            format!(
                "Remove the old copy (the Lighter files in {dir}) and point any link to it, such as \
                 ~/.local/bin/lighter, at the new one."
            ),
        ],
        Channel::Deb => vec![format!("In the download folder, run:\n       sudo apt install ./{file}")],
        Channel::Rpm => vec![format!(
            "In the download folder, run:\n       {}",
            match i.rpm_tool {
                RpmTool::Dnf => format!("sudo dnf install ./{file}"),
                RpmTool::Zypper => format!("sudo zypper install --allow-unsigned-rpm ./{file}"),
                RpmTool::Rpm => format!("sudo rpm -U --nosignature {file}"),
            }
        )],
        Channel::AppImage => {
            let mut steps = vec![
                format!("chmod +x {file}"),
                format!("./{file} lighter shell install, so the file manager menus open the new AppImage"),
            ];
            if let Some(old) = &i.appimage {
                steps.push(format!("Delete {}.", old.display()));
            }
            steps
        }
        Channel::Oci => vec![
            format!("docker load -i {file} (or podman load -i {file})"),
            format!("Use localhost/lighter:{NEXT}, then remove this one with docker rmi localhost/lighter:{VERSION}"),
        ],
        Channel::Gpo | Channel::Intune | Channel::Sccm => Vec::new(),
    };
    for (n, step) in steps.iter().enumerate() {
        out.push_str(&format!("  {}. {step}\n", n + 2));
    }
    out.push_str(&format!(
        "\n{NEXT} is the newest version on that page. SHA256SUMS there lists every file's checksum.\n"
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installation(channel: Option<Channel>, os: Os) -> Installation {
        Installation {
            channel,
            os,
            arch: Arch::X86_64,
            dir: PathBuf::from("/opt/lighter"),
            machine: false,
            bundle: None,
            appimage: None,
            rpm_tool: RpmTool::Dnf,
        }
    }

    #[test]
    fn every_channel_name_parses() {
        for name in ["msi", "zip", "gpo", "intune", "sccm", "dmg", "tar", "deb", "rpm", "appimage", "oci"] {
            assert!(Channel::parse(name).is_some(), "{name}");
        }
        assert_eq!(Channel::parse(" DEB\n"), Some(Channel::Deb));
        assert_eq!(Channel::parse("snap"), None);
    }

    #[test]
    fn asset_names_follow_the_release_matrix() {
        let names = [
            (Channel::Msi, Os::Windows, Arch::Aarch64, "Lighter-<version>-arm64.msi"),
            (Channel::Zip, Os::Windows, Arch::X86_64, "Lighter-<version>-x64-portable.zip"),
            (Channel::Dmg, Os::Macos, Arch::Aarch64, "Lighter-<version>-universal.dmg"),
            (Channel::Tar, Os::Macos, Arch::X86_64, "lighter-<version>-macos-universal.tar.xz"),
            (Channel::Tar, Os::Linux, Arch::Aarch64, "lighter-<version>-linux-aarch64.tar.xz"),
            (Channel::Deb, Os::Linux, Arch::X86_64, "lighter-app_<version>-1_amd64.deb"),
            (Channel::Rpm, Os::Linux, Arch::Aarch64, "lighter-app-<version>-1.aarch64.rpm"),
            (Channel::AppImage, Os::Linux, Arch::X86_64, "Lighter-<version>-x86_64.AppImage"),
            (Channel::Oci, Os::Linux, Arch::Aarch64, "lighter-<version>-oci-arm64.tar"),
        ];
        for (channel, os, arch, name) in names {
            assert_eq!(asset(channel, os, arch).as_deref(), Some(name), "{channel:?}");
        }
        assert_eq!(asset(Channel::Gpo, Os::Windows, Arch::X86_64), None);
    }

    #[test]
    fn package_channels_print_the_install_command() {
        let text = instructions(&installation(Some(Channel::Deb), Os::Linux));
        assert!(text.contains("sudo apt install ./lighter-app_<version>-1_amd64.deb"), "{text}");
        assert!(text.contains(&format!("{REPOSITORY}/releases/latest")), "{text}");
        let mut rpm = installation(Some(Channel::Rpm), Os::Linux);
        assert!(instructions(&rpm).contains("sudo dnf install ./lighter-app-<version>-1.x86_64.rpm"));
        rpm.rpm_tool = RpmTool::Zypper;
        assert!(instructions(&rpm).contains("sudo zypper install --allow-unsigned-rpm ./lighter-app-"));
        rpm.rpm_tool = RpmTool::Rpm;
        assert!(instructions(&rpm).contains("sudo rpm -U --nosignature lighter-app-"));
    }

    #[test]
    fn per_machine_msi_upgrades_for_all_users() {
        let mut msi = installation(Some(Channel::Msi), Os::Windows);
        assert!(instructions(&msi).contains("Open it. It replaces this version"));
        msi.machine = true;
        let text = instructions(&msi);
        assert!(text.contains("for all users") && text.contains("msiexec /i Lighter-<version>-x64.msi ALLUSERS=1"));
    }

    #[test]
    fn managed_installs_point_to_it() {
        for channel in [Channel::Gpo, Channel::Intune, Channel::Sccm] {
            let text = instructions(&installation(Some(channel), Os::Windows));
            assert!(text.contains("Your IT department") && !text.contains("To update:"), "{text}");
        }
    }

    #[test]
    fn appimage_and_tarballs_reinstall_the_menus() {
        let mut appimage = installation(Some(Channel::AppImage), Os::Linux);
        appimage.appimage = Some(PathBuf::from("/home/ana/Apps/Lighter-1.0.0-x86_64.AppImage"));
        let text = instructions(&appimage);
        assert!(text.contains("./Lighter-<version>-x86_64.AppImage lighter shell install"), "{text}");
        assert!(text.contains("Delete /home/ana/Apps/Lighter-1.0.0-x86_64.AppImage."), "{text}");
        let text = instructions(&installation(Some(Channel::Tar), Os::Linux));
        assert!(text.contains("./lighter-<version>-linux-x86_64/lighter shell install"), "{text}");
        let text = instructions(&installation(Some(Channel::Tar), Os::Macos));
        assert!(text.contains("curl -LO ") && text.contains("/releases/download/v<version>/lighter-<version>-macos"));
    }

    #[test]
    fn unrecorded_builds_are_not_sent_to_a_download() {
        let text = instructions(&installation(None, Os::Linux));
        assert!(text.contains("no record of a release install") && !text.contains("To update:"), "{text}");
    }
}
