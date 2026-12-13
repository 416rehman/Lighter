//! `Lighter.app` and the DMG made from it.
//!
//! The bundle is assembled from the universal files ([`layout`]), its `Info.plist` and
//! `Credits.rtf` templates, `Lighter.icns` ([`icns`]) and `uninstall.sh`, then sealed: the last
//! step of the inside-out signing whose first three steps `cargo xtask sign` did on each dist
//! folder. Sealing re-signs only the main executable (`lighter-app`, with its entitlements) and
//! records every other file's hash; the nested executables keep the signatures `sign` gave them.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, ensure};

use super::inputs::{Inputs, version_text};
use super::layout::{self, Kind, fill, set_mode, write};
use super::{icns, signature};
use crate::audit;
use crate::package::{Artifact, Layout, Output, Repository, Scratch, Version, sbom};
use crate::ui;
use crate::workspace::{replace_dir, run};

const INFO_PLIST: &str = include_str!("../../../packaging/macos/Info.plist");
const CREDITS: &str = include_str!("../../../packaging/macos/Credits.rtf");
const UNINSTALL: &str = include_str!("../../../packaging/macos/uninstall.sh");

pub fn info_plist(version: &Version, minimum_system: &str) -> Result<String> {
    fill(
        "packaging/macos/Info.plist",
        INFO_PLIST,
        &[("VERSION", &version.to_string()), ("MINIMUM_SYSTEM_VERSION", minimum_system)],
    )
}

pub fn credits(repository: &Repository) -> Result<String> {
    fill("packaging/macos/Credits.rtf", CREDITS, &[("REPOSITORY", &repository.url())])
}

/// Writes the complete, not yet sealed bundle at `app`.
pub fn stage(inputs: &Inputs, repository: &Repository, app: &Path) -> Result<()> {
    layout::stage(inputs, Kind::App, app)?;
    let contents = app.join("Contents");
    write(&contents.join("Info.plist"), info_plist(&inputs.version, &version_text(inputs.minimum_system))?.as_bytes())?;
    let resources = contents.join("Resources");
    write(&resources.join("Lighter.icns"), &icns::lighter_icns())?;
    write(&resources.join("Credits.rtf"), credits(repository)?.as_bytes())?;
    let uninstall = resources.join("uninstall.sh");
    write(&uninstall, UNINSTALL.as_bytes())?;
    set_mode(&uninstall, 0o755)
}

/// Builds `packages/<ver>/macos/Lighter.app`: staged, sealed, checked by codesign and the
/// audit, then moved into place.
pub fn build(inputs: &Inputs, layout: &Layout, repository: &Repository, scratch: &Scratch) -> Result<PathBuf> {
    let staged = scratch.join("app").join("Lighter.app");
    stage(inputs, repository, &staged)?;
    let entitlements = scratch.join("lighter.entitlements");
    write(&entitlements, signature::ENTITLEMENTS.as_bytes())?;
    // Finder metadata and resource forks make codesign refuse the bundle.
    run(Command::new("xattr").arg("-cr").arg(&staged))?;
    run(Command::new("codesign")
        .args(["--force", "--sign", "-", "--options", "runtime", "--timestamp=none", "--entitlements"])
        .arg(&entitlements)
        .arg(&staged))?;
    run(Command::new("codesign").args(["--verify", "--deep", "--strict", "--verbose=2"]).arg(&staged))?;
    super::audit(&staged, &audit::expect_for_dir(&staged))?;

    let dest = layout.macos_app();
    layout::create_parent(&dest)?;
    replace_dir(&staged, &dest)?;
    ui::status("Packaged", format!("{} (minimum macOS {})", ui::path(&dest), version_text(inputs.minimum_system)));
    Ok(dest)
}

/// `Lighter-<ver>-universal.dmg` from the bundle `build` wrote: the app and an `Applications`
/// link to drag it onto, in an APFS image compressed with LZFSE (ULFO, macOS 10.11 and later).
/// The image itself is not signed: an ad-hoc signature on it would prove nothing.
pub fn dmg(inputs: &Inputs, layout: &Layout, scratch: &Scratch) -> Result<PathBuf> {
    let app = layout.macos_app();
    ensure!(app.is_dir(), "{} does not exist; package-macos --format app writes it", app.display());
    let root = scratch.join("dmg");
    std::fs::create_dir_all(&root)?;
    run(Command::new("ditto").arg(&app).arg(root.join("Lighter.app")))?;
    run(Command::new("ln").args(["-s", "/Applications"]).arg(root.join("Applications")))?;
    let image = scratch.join("Lighter.dmg");
    run(Command::new("hdiutil")
        .args(["create", "-quiet", "-volname", "Lighter", "-srcfolder"])
        .arg(&root)
        .args(["-fs", "APFS", "-format", "ULFO", "-ov"])
        .arg(&image))?;
    run(Command::new("hdiutil").args(["verify", "-quiet"]).arg(&image))?;
    let output = Output::create(layout, Artifact::Dmg)?;
    output.adopt(&image)?;
    output.finish(&sbom::Contents {
        dists: inputs.dists.iter().map(|d| d.dir.as_path()).collect(),
        components: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package_macos::inputs::tests::{both, version};

    fn repository() -> Repository {
        Repository::parse("https://github.com/lighter-app/lighter").unwrap()
    }

    #[test]
    fn the_info_plist_declares_everything_the_bundle_needs() {
        let text = info_plist(&version(), "12.0").unwrap();
        let plist = plist::Value::from_reader_xml(text.as_bytes()).unwrap();
        let dict = plist.as_dictionary().unwrap();
        let string = |key: &str| dict.get(key).and_then(|v| v.as_string()).unwrap_or_else(|| panic!("{key}"));
        assert_eq!(string("CFBundleIdentifier"), crate::package::MACOS_BUNDLE_ID);
        assert_eq!(string("CFBundleName"), crate::package::PRODUCT);
        assert_eq!(string("CFBundleDisplayName"), crate::package::PRODUCT);
        assert_eq!(string("CFBundleExecutable"), "lighter-app");
        assert_eq!(string("CFBundlePackageType"), "APPL");
        assert_eq!(string("CFBundleShortVersionString"), "1.4.0");
        assert_eq!(string("CFBundleVersion"), "1.4.0");
        assert_eq!(string("LSMinimumSystemVersion"), "12.0");
        assert_eq!(string("LSApplicationCategoryType"), "public.app-category.utilities");
        assert_eq!(string("CFBundleIconFile"), "Lighter");
        assert_eq!(dict.get("NSHighResolutionCapable").and_then(|v| v.as_boolean()), Some(true));

        let documents = dict.get("CFBundleDocumentTypes").and_then(|v| v.as_array()).unwrap();
        assert_eq!(documents.len(), 1);
        let document = documents[0].as_dictionary().unwrap();
        assert_eq!(document.get("CFBundleTypeRole").and_then(|v| v.as_string()), Some("Viewer"));
        assert_eq!(document.get("LSHandlerRank").and_then(|v| v.as_string()), Some("Alternate"));
        let types = document.get("LSItemContentTypes").and_then(|v| v.as_array()).unwrap();
        assert_eq!(types.iter().filter_map(|t| t.as_string()).collect::<Vec<_>>(), ["public.item"]);

        let services = dict.get("NSServices").and_then(|v| v.as_array()).unwrap();
        assert_eq!(services.len(), 1);
        let service = services[0].as_dictionary().unwrap();
        let menu = service.get("NSMenuItem").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(menu.get("default").and_then(|v| v.as_string()), Some("Make Lighter"));
        assert_eq!(service.get("NSMessage").and_then(|v| v.as_string()), Some("makeLighter"));
        assert_eq!(service.get("NSPortName").and_then(|v| v.as_string()), Some("Lighter"));
        let send = service.get("NSSendFileTypes").and_then(|v| v.as_array()).unwrap();
        assert_eq!(send.iter().filter_map(|t| t.as_string()).collect::<Vec<_>>(), ["public.item"]);
        assert!(service.get("NSRequiredContext").and_then(|v| v.as_dictionary()).is_some_and(|d| d.is_empty()));

        let rc = info_plist(&Version::parse("2.0.0-rc.3").unwrap(), "12.0").unwrap();
        assert!(rc.contains("<string>2.0.0-rc.3</string>"));
    }

    #[test]
    fn the_credits_are_plain_rtf_naming_the_licences_and_the_notices() {
        let rtf = credits(&repository()).unwrap();
        assert!(rtf.starts_with("{\\rtf1\\ansi"));
        assert!(rtf.is_ascii());
        let depth = rtf.chars().try_fold(0i32, |depth, c| {
            let next = depth + i32::from(c == '{') - i32::from(c == '}');
            (next >= 0).then_some(next)
        });
        assert_eq!(depth, Some(0), "unbalanced braces");
        assert!(rtf.contains("MIT License or the Apache License 2.0"));
        assert!(rtf.contains("THIRD_PARTY_NOTICES.txt"));
        assert!(rtf.contains("HYPERLINK \"https://github.com/lighter-app/lighter\""));
    }

    #[test]
    fn the_uninstaller_is_a_posix_shell_script() {
        assert!(UNINSTALL.starts_with("#!/bin/sh\n"));
        for removed in ["/usr/local/bin/lighter", "Make Lighter.workflow", "lsregister", "pbs"] {
            assert!(UNINSTALL.contains(removed), "{removed}");
        }
    }

    #[test]
    fn the_staged_bundle_holds_the_icon_credits_and_uninstaller() {
        let root = crate::testutil::dir("macos-app-stage");
        let inputs = Inputs::from_dists(both(&root.join("dist")), version()).unwrap();
        let app = root.join("Lighter.app");
        stage(&inputs, &repository(), &app).unwrap();
        let resources = app.join("Contents/Resources");
        assert_eq!(std::fs::read(resources.join("Lighter.icns")).unwrap(), icns::lighter_icns());
        assert!(std::fs::read_to_string(resources.join("Credits.rtf")).unwrap().contains("lighter-app/lighter"));
        assert_eq!(std::fs::read_to_string(resources.join("uninstall.sh")).unwrap(), UNINSTALL);
        let plist = plist::Value::from_file(app.join("Contents/Info.plist")).unwrap();
        assert_eq!(
            plist.as_dictionary().unwrap().get("LSMinimumSystemVersion").and_then(|v| v.as_string()),
            Some("12.0")
        );
        // Everything but the seal (_CodeSignature, written by codesign on macOS) passes the audit.
        let found = crate::audit::audit_tree(&app, &crate::audit::expect_for_dir(&app)).unwrap();
        assert!(found.findings.is_empty(), "{:?}", found.findings);
        assert_eq!(found.own, 4);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
