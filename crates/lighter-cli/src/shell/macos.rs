//! macOS: the Finder Quick Action `Make Lighter.workflow` in `~/Library/Services` (runs
//! `lighter --from-shell` on the selection), and the status of the `NSServices` entry that
//! `Lighter.app` declares itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{ShellOptions, exe_path};

const WORKFLOW: &str = "Make Lighter.workflow";
/// The Lighter mark as a template image (`NSIconName` names it): Finder draws it in the menu's
/// text colour, in light and dark mode. Written by `build.rs`.
const ICON_FILES: [(&str, &[u8]); 2] = [
    ("LighterTemplate.png", include_bytes!(concat!(env!("OUT_DIR"), "/LighterTemplate.png"))),
    ("LighterTemplate@2x.png", include_bytes!(concat!(env!("OUT_DIR"), "/LighterTemplate@2x.png"))),
];

fn services_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute());
    Ok(home.ok_or("cannot find your home folder (HOME is not set)")?.join("Library/Services"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSServices</key>
	<array>
		<dict>
			<key>NSBackgroundColorName</key>
			<string>background</string>
			<key>NSIconName</key>
			<string>LighterTemplate</string>
			<key>NSMenuItem</key>
			<dict>
				<key>default</key>
				<string>Make Lighter</string>
			</dict>
			<key>NSMessage</key>
			<string>runWorkflowAsService</string>
			<key>NSRequiredContext</key>
			<dict>
				<key>NSApplicationIdentifier</key>
				<string>com.apple.finder</string>
			</dict>
			<key>NSSendFileTypes</key>
			<array>
				<string>public.item</string>
			</array>
		</dict>
	</array>
</dict>
</plist>
"#;

/// The Automator document: one "Run Shell Script" action receiving the selection as arguments.
fn document(command: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AMApplicationBuild</key>
	<string>523</string>
	<key>AMApplicationVersion</key>
	<string>2.10</string>
	<key>AMDocumentVersion</key>
	<string>2</string>
	<key>actions</key>
	<array>
		<dict>
			<key>action</key>
			<dict>
				<key>AMAccepts</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Optional</key>
					<true/>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>AMActionVersion</key>
				<string>2.0.3</string>
				<key>AMApplication</key>
				<array>
					<string>Automator</string>
				</array>
				<key>AMParameterProperties</key>
				<dict>
					<key>COMMAND_STRING</key>
					<dict/>
					<key>CheckedForUserDefaultShell</key>
					<dict/>
					<key>inputMethod</key>
					<dict/>
					<key>shell</key>
					<dict/>
					<key>source</key>
					<dict/>
				</dict>
				<key>AMProvides</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>ActionBundlePath</key>
				<string>/System/Library/Automator/Run Shell Script.action</string>
				<key>ActionName</key>
				<string>Run Shell Script</string>
				<key>ActionParameters</key>
				<dict>
					<key>COMMAND_STRING</key>
					<string>{command}</string>
					<key>CheckedForUserDefaultShell</key>
					<true/>
					<key>inputMethod</key>
					<integer>1</integer>
					<key>shell</key>
					<string>/bin/sh</string>
					<key>source</key>
					<string></string>
				</dict>
				<key>BundleIdentifier</key>
				<string>com.apple.RunShellScript</string>
				<key>CFBundleVersion</key>
				<string>2.0.3</string>
				<key>CanShowSelectedItemsWhenRun</key>
				<false/>
				<key>CanShowWhenRun</key>
				<true/>
				<key>Category</key>
				<array>
					<string>AMCategoryUtilities</string>
				</array>
				<key>Class Name</key>
				<string>RunShellScriptAction</string>
				<key>InputUUID</key>
				<string>1E5B3C7A-6C2B-4F1E-9F0A-7A1D2C3B4E50</string>
				<key>Keywords</key>
				<array>
					<string>Shell</string>
					<string>Script</string>
				</array>
				<key>OutputUUID</key>
				<string>1E5B3C7A-6C2B-4F1E-9F0A-7A1D2C3B4E51</string>
				<key>UUID</key>
				<string>1E5B3C7A-6C2B-4F1E-9F0A-7A1D2C3B4E52</string>
				<key>UnlocalizedApplications</key>
				<array>
					<string>Automator</string>
				</array>
				<key>arguments</key>
				<dict/>
				<key>isViewVisible</key>
				<integer>1</integer>
			</dict>
			<key>isViewVisible</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>connectors</key>
	<dict/>
	<key>workflowMetaData</key>
	<dict>
		<key>applicationBundleIDsByPath</key>
		<dict/>
		<key>applicationPaths</key>
		<array/>
		<key>inputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>outputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>presentationMode</key>
		<integer>15</integer>
		<key>processesInput</key>
		<false/>
		<key>serviceApplicationBundleID</key>
		<string>com.apple.finder</string>
		<key>serviceApplicationPath</key>
		<string>/System/Library/CoreServices/Finder.app</string>
		<key>serviceInputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>serviceOutputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>serviceProcessesInput</key>
		<false/>
		<key>systemImageName</key>
		<string>NSActionTemplate</string>
		<key>useAutomaticInputType</key>
		<false/>
		<key>workflowTypeIdentifier</key>
		<string>com.apple.Automator.servicesMenu</string>
	</dict>
</dict>
</plist>
"#,
        command = xml_escape(command)
    )
}

fn write(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Asks the services database to pick the change up now instead of at next login.
fn refresh_services() {
    let _ = Command::new("/System/Library/CoreServices/pbs")
        .arg("-update")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `Lighter.app` holding this executable, if any.
fn app_bundle(exe: &Path) -> Option<PathBuf> {
    exe.ancestors().find(|a| a.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
}

pub fn install(options: &ShellOptions) -> Result<String, String> {
    let exe = exe_path()?;
    let workflow = services_dir()?.join(WORKFLOW);
    if options.if_missing && workflow.join("Contents/document.wflow").is_file() {
        return Ok(format!("Make Lighter is already in Finder's Quick Actions ({})\n", workflow.display()));
    }
    let command = format!("{} --from-shell \"$@\"", sh_quote(&exe.to_string_lossy()));
    write(&workflow.join("Contents/Info.plist"), INFO_PLIST.as_bytes())?;
    write(&workflow.join("Contents/document.wflow"), document(&command).as_bytes())?;
    for (name, png) in ICON_FILES {
        write(&workflow.join("Contents/Resources").join(name), png)?;
    }
    refresh_services();
    let mut out = format!("Make Lighter is in Finder's Quick Actions ({})\n", workflow.display());
    if app_bundle(&exe).is_none() {
        out.push_str("  Notifications without Undo/Open: they need lighter inside Lighter.app; use `lighter undo`\n");
    }
    Ok(out)
}

pub fn uninstall(_options: &ShellOptions) -> Result<String, String> {
    let workflow = services_dir()?.join(WORKFLOW);
    if !workflow.exists() {
        return Ok("Make Lighter was not installed for this user\n".to_owned());
    }
    fs::remove_dir_all(&workflow).map_err(|e| format!("cannot remove {}: {e}", workflow.display()))?;
    refresh_services();
    Ok("Removed Make Lighter from Finder's Quick Actions\n".to_owned())
}

pub fn menu_installed() -> Result<bool, String> {
    Ok(services_dir()?.join(WORKFLOW).join("Contents/document.wflow").is_file())
}

pub fn status() -> Result<String, String> {
    let exe = exe_path()?;
    let workflow = services_dir()?.join(WORKFLOW);
    let mut out = format!(
        "Quick Action  {}\n",
        if workflow.join("Contents/document.wflow").is_file() {
            format!("installed ({})", workflow.display())
        } else {
            "not installed".to_owned()
        }
    );
    let services = app_bundle(&exe)
        .and_then(|app| fs::read_to_string(app.join("Contents/Info.plist")).ok())
        .is_some_and(|plist| plist.contains("NSServices"));
    out.push_str(&format!(
        "Services      {}\n",
        if services { "Lighter.app declares Make Lighter" } else { "no Lighter.app services entry for this lighter" }
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_command_is_escaped() {
        let doc = document("'/Applications/Lighter.app/Contents/MacOS/lighter' --from-shell \"$@\"");
        assert!(doc.contains("--from-shell &quot;$@&quot;"));
        assert_eq!(sh_quote("/a b/it's"), "'/a b/it'\\''s'");
    }
}
