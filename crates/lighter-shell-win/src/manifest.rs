//! The sparse ("packaged with external location") MSIX manifest that puts `Make Lighter` on the
//! Windows 11 top-level context menu, and the side-by-side manifest fragment that gives
//! `lighter.exe` the same package identity.

use std::fmt;
use std::str::FromStr;

use crate::assets;

/// Package identity name of the sparse package.
pub const PACKAGE_NAME: &str = "Lighter.ShellExtension";
/// `Application/@Id`; also the `applicationId` of the executable's `msix` manifest element.
pub const APPLICATION_ID: &str = "Lighter";
/// `desktop5:Verb/@Id`.
pub const VERB_ID: &str = "MakeLighter";
/// Executable the package application points at, relative to the external location.
pub const CLI_EXECUTABLE: &str = "lighter.exe";
/// The COM server DLL, relative to the external location.
pub const DLL_NAME: &str = "lighter_shell_ext.dll";
/// File name the installer gives the signed package, next to the DLL.
pub const PACKAGE_FILE_NAME: &str = "Lighter.ShellExtension.msix";
/// `AllowExternalContent` (and so sparse packages) exists from Windows 10 2004.
pub const MIN_VERSION: &str = "10.0.19041.0";
pub const MAX_VERSION_TESTED: &str = "10.0.26100.0";

/// A four-part package version (`major.minor.build.revision`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageVersion(pub [u16; 4]);

impl PackageVersion {
    /// This crate's version, padded with a zero revision.
    pub fn of_crate() -> Self {
        env!("CARGO_PKG_VERSION").parse().unwrap_or(PackageVersion([1, 0, 0, 0]))
    }
}

impl fmt::Display for PackageVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

impl FromStr for PackageVersion {
    type Err = ManifestError;

    /// Accepts 1 to 4 numeric parts (`1.2`, `1.2.3`, `1.2.3.4`); a semver pre-release or build
    /// suffix (`1.2.3-beta.1`) is ignored because package versions are numeric only.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let core = s.trim().split(['-', '+']).next().unwrap_or_default();
        let mut parts = [0u16; 4];
        let mut count = 0;
        for piece in core.split('.') {
            if count == 4 {
                return Err(ManifestError::Version(s.to_owned()));
            }
            parts[count] = piece.parse().map_err(|_| ManifestError::Version(s.to_owned()))?;
            count += 1;
        }
        if count == 0 {
            return Err(ManifestError::Version(s.to_owned()));
        }
        Ok(PackageVersion(parts))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("package version {0:?} must be 1 to 4 dot-separated numbers, each at most 65535")]
    Version(String),
    #[error(
        "publisher {0:?} must be the signing certificate's subject as Windows writes it, e.g. \"CN=The Lighter Authors, O=Lighter, C=US\": RDNs joined by \", \", values holding , + = \" < > # ; in double quotes"
    )]
    Publisher(String),
    #[error("{field} {value:?} is invalid: {rule}")]
    Field { field: &'static str, value: String, rule: &'static str },
}

/// Everything that varies in the sparse package manifest. [`SparseManifest::new`] fills in
/// Lighter's fixed values; only the publisher (the signing certificate's subject) and the version
/// differ between development and release builds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseManifest {
    pub publisher: String,
    pub version: PackageVersion,
    pub display_name: String,
    pub publisher_display_name: String,
    pub description: String,
    /// CLSID of the `IExplorerCommand` class, without braces.
    pub clsid: String,
}

impl SparseManifest {
    pub fn new(publisher: impl Into<String>, version: PackageVersion) -> Self {
        SparseManifest {
            publisher: publisher.into(),
            version,
            display_name: "Lighter".to_owned(),
            publisher_display_name: "The Lighter Authors".to_owned(),
            description: "Make files lighter from the Explorer context menu".to_owned(),
            clsid: crate::CLSID.to_owned(),
        }
    }

    /// Checks the values the AppX schema constrains, so packaging fails with a clear message
    /// instead of a MakeAppx schema error.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !valid_publisher(&self.publisher) {
            return Err(ManifestError::Publisher(self.publisher.clone()));
        }
        let text_fields = [
            ("display name", &self.display_name),
            ("publisher display name", &self.publisher_display_name),
            ("description", &self.description),
        ];
        for (field, value) in text_fields {
            if value.trim().is_empty() || value.chars().count() > 256 {
                return Err(ManifestError::Field { field, value: value.clone(), rule: "1 to 256 characters" });
            }
        }
        let guid_ok = self.clsid.len() == 36
            && self
                .clsid
                .char_indices()
                .all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() });
        if !guid_ok {
            return Err(ManifestError::Field {
                field: "CLSID",
                value: self.clsid.clone(),
                rule: "a GUID like 6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A11 without braces",
            });
        }
        Ok(())
    }

    /// `AppxManifest.xml` for the sparse package.
    pub fn to_xml(&self) -> String {
        let publisher = escape(&self.publisher);
        let display_name = escape(&self.display_name);
        let publisher_display_name = escape(&self.publisher_display_name);
        let description = escape(&self.description);
        let clsid = escape(&self.clsid);
        let version = self.version;
        let store_logo = assets::STORE_LOGO.manifest_path;
        let logo_150 = assets::SQUARE_150_LOGO.manifest_path;
        let logo_44 = assets::SQUARE_44_LOGO.manifest_path;
        let mut item_types = String::new();
        // `*` covers files of every type and `Directory` folders; a mixed selection matches both.
        // `Directory\Background` is deliberately absent: an empty-space click must not quietly
        // optimize a whole folder.
        for item_type in ["*", "Directory"] {
            item_types.push_str(&format!(
                "            <desktop5:ItemType Type=\"{item_type}\">\n              \
                 <desktop5:Verb Id=\"{VERB_ID}\" Clsid=\"{clsid}\" />\n            </desktop5:ItemType>\n"
            ));
        }
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap10="http://schemas.microsoft.com/appx/manifest/uap/windows10/10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  xmlns:desktop4="http://schemas.microsoft.com/appx/manifest/desktop/windows10/4"
  xmlns:desktop5="http://schemas.microsoft.com/appx/manifest/desktop/windows10/5"
  xmlns:com="http://schemas.microsoft.com/appx/manifest/com/windows10"
  IgnorableNamespaces="uap uap10 rescap desktop4 desktop5 com">
  <Identity Name="{PACKAGE_NAME}" Publisher="{publisher}" Version="{version}" ProcessorArchitecture="neutral" />
  <Properties>
    <DisplayName>{display_name}</DisplayName>
    <PublisherDisplayName>{publisher_display_name}</PublisherDisplayName>
    <Logo>{store_logo}</Logo>
    <uap10:AllowExternalContent>true</uap10:AllowExternalContent>
  </Properties>
  <Resources>
    <Resource Language="en-us" />
  </Resources>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="{MIN_VERSION}" MaxVersionTested="{MAX_VERSION_TESTED}" />
  </Dependencies>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
    <rescap:Capability Name="unvirtualizedResources" />
  </Capabilities>
  <Applications>
    <Application Id="{APPLICATION_ID}" Executable="{CLI_EXECUTABLE}" uap10:TrustLevel="mediumIL" uap10:RuntimeBehavior="win32App">
      <uap:VisualElements AppListEntry="none" DisplayName="{display_name}" Description="{description}" BackgroundColor="transparent" Square150x150Logo="{logo_150}" Square44x44Logo="{logo_44}" />
      <Extensions>
        <desktop4:Extension Category="windows.fileExplorerContextMenus">
          <desktop4:FileExplorerContextMenus>
{item_types}          </desktop4:FileExplorerContextMenus>
        </desktop4:Extension>
        <com:Extension Category="windows.comServer">
          <com:ComServer>
            <com:SurrogateServer DisplayName="{display_name} Explorer command">
              <com:Class Id="{clsid}" Path="{DLL_NAME}" ThreadingModel="STA" />
            </com:SurrogateServer>
          </com:ComServer>
        </com:Extension>
      </Extensions>
    </Application>
  </Applications>
</Package>
"#
        )
    }

    /// The `msix` element `lighter.exe` embeds in its application manifest to run with the
    /// package's identity (toasts, share, AUMID). `publisher` and `packageName` must equal the
    /// package `Identity`, `applicationId` the `Application/@Id`.
    pub fn identity_fragment(&self) -> String {
        format!(
            "<msix xmlns=\"urn:schemas-microsoft-com:msix.v1\" publisher=\"{}\" packageName=\"{PACKAGE_NAME}\" applicationId=\"{APPLICATION_ID}\" />",
            escape(&self.publisher)
        )
    }

    /// A complete side-by-side manifest for `lighter.exe` carrying the identity fragment, plus
    /// the settings every Lighter executable wants: long paths, UTF-8 code page, Windows 10/11
    /// compatibility. Embed it as resource 1 of type 24 (`RT_MANIFEST`).
    pub fn executable_manifest(&self) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly manifestVersion="1.0" xmlns="urn:schemas-microsoft-com:asm.v1">
  <assemblyIdentity type="win32" name="Lighter.Cli" version="{version}" />
  {fragment}
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}" />
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
</assembly>
"#,
            version = self.version,
            fragment = self.identity_fragment()
        )
    }
}

/// Attribute types the AppX schema allows in a publisher, besides `OID.<arc>.<arc>…`.
#[rustfmt::skip]
const PUBLISHER_ATTRIBUTES: [&str; 20] = [
    "CN", "L", "O", "OU", "E", "C", "S", "STREET", "T", "G", "I", "SN", "DC", "SERIALNUMBER", "Description",
    "PostalCode", "POBox", "Phone", "X21Address", "dnQualifier",
];

/// The AppX schema's `ST_Publisher` rule plus what MakeAppx enforces beyond it (checked against
/// MakeAppx 10.0.26100): RDNs joined by exactly `", "`; case-sensitive attribute types; values
/// either unquoted (none of `,+="<>#;`, no surrounding whitespace) or quoted with embedded quotes
/// doubled. Control characters are refused too: XML attribute normalization would turn them into
/// spaces, and the identity would no longer match the certificate.
fn valid_publisher(publisher: &str) -> bool {
    if publisher.is_empty() || publisher.len() > 8192 || publisher.chars().any(char::is_control) {
        return false;
    }
    let mut rest = publisher;
    loop {
        let Some((attribute, after)) = rest.split_once('=') else { return false };
        if !(PUBLISHER_ATTRIBUTES.contains(&attribute) || is_oid(attribute)) {
            return false;
        }
        let Some(value_len) = publisher_value_len(after) else { return false };
        match after[value_len..].strip_prefix(", ") {
            Some(next) => rest = next,
            None => return value_len == after.len(),
        }
    }
}

/// `OID.` and at least two dot-separated arcs without leading zeros.
fn is_oid(attribute: &str) -> bool {
    attribute.strip_prefix("OID.").is_some_and(|arcs| {
        arcs.split('.').count() >= 2
            && arcs.split('.').all(|arc| {
                !arc.is_empty() && arc.bytes().all(|b| b.is_ascii_digit()) && (arc == "0" || !arc.starts_with('0'))
            })
    })
}

/// Length of the RDN value at the start of `text`, or `None` if it is malformed.
fn publisher_value_len(text: &str) -> Option<usize> {
    if let Some(quoted) = text.strip_prefix('"') {
        let mut chars = quoted.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '"' && chars.next_if(|&(_, next)| next == '"').is_none() {
                return Some(i + 2);
            }
        }
        return None;
    }
    let len = text.find(',').unwrap_or(text.len());
    let value = &text[..len];
    let clean = !value.is_empty()
        && !value.starts_with(char::is_whitespace)
        && !value.ends_with(char::is_whitespace)
        && !value.contains(['+', '=', '"', '<', '>', '#', ';']);
    clean.then_some(len)
}

/// Escapes text for XML element content and double- or single-quoted attributes.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Characters XML 1.0 cannot represent at all are dropped rather than producing an
            // unparseable manifest.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOUNDATION: &str = "http://schemas.microsoft.com/appx/manifest/foundation/windows10";
    const UAP: &str = "http://schemas.microsoft.com/appx/manifest/uap/windows10";
    const UAP10: &str = "http://schemas.microsoft.com/appx/manifest/uap/windows10/10";
    const RESCAP: &str = "http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities";
    const DESKTOP4: &str = "http://schemas.microsoft.com/appx/manifest/desktop/windows10/4";
    const DESKTOP5: &str = "http://schemas.microsoft.com/appx/manifest/desktop/windows10/5";
    const COM: &str = "http://schemas.microsoft.com/appx/manifest/com/windows10";

    fn sample() -> SparseManifest {
        SparseManifest::new("CN=The Lighter Authors, O=Lighter, C=US", PackageVersion([1, 2, 3, 0]))
    }

    fn find<'a>(doc: &'a roxmltree::Document<'_>, ns: &str, name: &str) -> Vec<roxmltree::Node<'a, 'a>> {
        doc.descendants()
            .filter(|n| n.is_element() && n.tag_name().namespace() == Some(ns) && n.tag_name().name() == name)
            .collect()
    }

    #[test]
    fn manifest_is_well_formed_and_complete() {
        let manifest = sample();
        manifest.validate().unwrap();
        let xml = manifest.to_xml();
        let doc = roxmltree::Document::parse(&xml).expect("well-formed XML");
        let root = doc.root_element();
        assert_eq!(root.tag_name().namespace(), Some(FOUNDATION));
        assert_eq!(root.tag_name().name(), "Package");
        let ignorable: Vec<&str> = root.attribute("IgnorableNamespaces").unwrap().split(' ').collect();
        for prefix in ["uap", "uap10", "rescap", "desktop4", "desktop5", "com"] {
            assert!(ignorable.contains(&prefix), "{prefix} must be ignorable");
            assert!(root.lookup_namespace_uri(Some(prefix)).is_some(), "{prefix} must be declared");
        }

        let identity = &find(&doc, FOUNDATION, "Identity")[0];
        assert_eq!(identity.attribute("Name"), Some(PACKAGE_NAME));
        assert_eq!(identity.attribute("Publisher"), Some("CN=The Lighter Authors, O=Lighter, C=US"));
        assert_eq!(identity.attribute("Version"), Some("1.2.3.0"));
        assert_eq!(identity.attribute("ProcessorArchitecture"), Some("neutral"));

        assert_eq!(find(&doc, UAP10, "AllowExternalContent")[0].text(), Some("true"));
        assert_eq!(find(&doc, FOUNDATION, "Logo")[0].text(), Some(r"Assets\StoreLogo.png"));
        let family = &find(&doc, FOUNDATION, "TargetDeviceFamily")[0];
        assert_eq!(family.attribute("Name"), Some("Windows.Desktop"));
        assert_eq!(family.attribute("MinVersion"), Some("10.0.19041.0"));

        let capabilities: Vec<&str> =
            find(&doc, RESCAP, "Capability").iter().filter_map(|n| n.attribute("Name")).collect();
        assert_eq!(capabilities, ["runFullTrust", "unvirtualizedResources"]);

        let app = &find(&doc, FOUNDATION, "Application")[0];
        assert_eq!(app.attribute("Executable"), Some("lighter.exe"));
        assert_eq!(app.attribute((UAP10, "TrustLevel")), Some("mediumIL"));
        assert_eq!(app.attribute((UAP10, "RuntimeBehavior")), Some("win32App"));
        let visuals = &find(&doc, UAP, "VisualElements")[0];
        assert_eq!(visuals.attribute("AppListEntry"), Some("none"));
        for attr in ["DisplayName", "Description", "BackgroundColor", "Square150x150Logo", "Square44x44Logo"] {
            assert!(visuals.attribute(attr).is_some(), "VisualElements@{attr}");
        }

        let menus = &find(&doc, DESKTOP4, "Extension")[0];
        assert_eq!(menus.attribute("Category"), Some("windows.fileExplorerContextMenus"));
        let types: Vec<&str> = find(&doc, DESKTOP5, "ItemType").iter().filter_map(|n| n.attribute("Type")).collect();
        assert_eq!(types, ["*", "Directory"]);
        for verb in find(&doc, DESKTOP5, "Verb") {
            assert_eq!(verb.attribute("Id"), Some("MakeLighter"));
            assert_eq!(verb.attribute("Clsid"), Some(crate::CLSID));
        }

        let com = &find(&doc, COM, "Extension")[0];
        assert_eq!(com.attribute("Category"), Some("windows.comServer"));
        assert_eq!(find(&doc, COM, "SurrogateServer").len(), 1);
        let class = &find(&doc, COM, "Class")[0];
        assert_eq!(class.attribute("Id"), Some(crate::CLSID));
        assert_eq!(class.attribute("Path"), Some("lighter_shell_ext.dll"));
        assert_eq!(class.attribute("ThreadingModel"), Some("STA"));
    }

    #[test]
    fn hostile_text_is_escaped() {
        let mut manifest = sample();
        manifest.publisher = "CN=A&B \"<x>\", O='q'".to_owned();
        manifest.description = "a\u{1}b & <c>".to_owned();
        let xml = manifest.to_xml();
        let doc = roxmltree::Document::parse(&xml).expect("still well-formed");
        assert_eq!(find(&doc, FOUNDATION, "Identity")[0].attribute("Publisher"), Some("CN=A&B \"<x>\", O='q'"));
        assert_eq!(find(&doc, UAP, "VisualElements")[0].attribute("Description"), Some("ab & <c>"));
    }

    #[test]
    fn identity_fragment_matches_the_package() {
        let manifest = sample();
        let exe = manifest.executable_manifest();
        let doc = roxmltree::Document::parse(&exe).expect("well-formed");
        let msix = doc.descendants().find(|n| n.tag_name().name() == "msix").unwrap();
        assert_eq!(msix.tag_name().namespace(), Some("urn:schemas-microsoft-com:msix.v1"));
        assert_eq!(msix.attribute("publisher"), Some(manifest.publisher.as_str()));
        assert_eq!(msix.attribute("packageName"), Some(PACKAGE_NAME));
        assert_eq!(msix.attribute("applicationId"), Some(APPLICATION_ID));
        roxmltree::Document::parse(&manifest.identity_fragment()).expect("fragment is a well-formed element");
    }

    #[test]
    fn versions_parse_strictly() {
        assert_eq!("1.0.0".parse::<PackageVersion>().unwrap(), PackageVersion([1, 0, 0, 0]));
        assert_eq!("2.5.1-beta.3".parse::<PackageVersion>().unwrap(), PackageVersion([2, 5, 1, 0]));
        assert_eq!("1.2.3.4".parse::<PackageVersion>().unwrap().to_string(), "1.2.3.4");
        for bad in ["", "1.2.3.4.5", "1.x", "70000.0", "-1"] {
            assert!(bad.parse::<PackageVersion>().is_err(), "{bad:?}");
        }
        assert_eq!(PackageVersion::of_crate().0[3], 0);
    }

    /// Publishers whose acceptance was observed with MakeAppx 10.0.26100 (`makeappx pack /nv`).
    const MAKEAPPX_ACCEPTS: &[&str] = &[
        "CN=The Lighter Authors",
        "CN=Lighter Dev, OID.2.25.311729368913984317654407730594956997722=1",
        "CN=\"Lighter, Inc.\", O=Lighter, C=US",
        "CN=\"a;b\", O=\"<x=y+z#>\"",
        "CN=\"a\"\"b\"",
        "CN=\" padded \", O=\"\"",
        "E=a@b.c, CN=x, CN=y",
        "CN=a  b & c's \\ d",
        "CN=\u{dc}n\u{ef}c\u{f6}d\u{e9}",
        "SERIALNUMBER=1, Description=x, PostalCode=1, POBox=2, Phone=3, X21Address=4, dnQualifier=5, STREET=s, T=t, \
         G=g, I=i, SN=sn, DC=dc, L=l, S=s, OU=ou",
    ];

    /// Publishers MakeAppx 10.0.26100 rejects (the last one it accepts, but the XML would read
    /// it back with a space).
    const MAKEAPPX_REJECTS: &[&str] = &[
        "",
        "Lighter",
        "CN=",
        "=x",
        "CN=a,",
        "CN=a, ",
        "C N=a",
        " CN=a",
        "CN=a ",
        "CN= a",
        "CN=a\u{a0}",
        "cn=a",
        "XX=a",
        "CN=a,O=b",
        "CN=a,  O=b",
        r"CN=Lighter\, Inc., C=US",
        "CN=A+B",
        "CN=A#B",
        "CN=A=B",
        "CN=a;b",
        "CN=a<b",
        "CN=a\"b",
        "CN=\"a\"b\"",
        "CN=\"a\\\"b\"",
        "CN=\"a\" ",
        "CN=\"unterminated",
        "OID.1=x",
        "OID.01.2=x",
        "CN=a\tb",
    ];

    #[test]
    fn publisher_rules_match_makeappx() {
        for good in MAKEAPPX_ACCEPTS {
            let mut m = sample();
            m.publisher = (*good).to_owned();
            m.validate().unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
        for bad in MAKEAPPX_REJECTS {
            let mut m = sample();
            m.publisher = (*bad).to_owned();
            assert!(matches!(m.validate(), Err(ManifestError::Publisher(_))), "{bad:?}");
        }
        let mut m = sample();
        m.publisher = format!("CN={}", "a".repeat(8190));
        assert!(m.validate().is_err(), "longer than 8192 bytes");
    }

    #[test]
    fn validation_rejects_bad_guids() {
        let mut m = sample();
        m.clsid = "{6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A11}".to_owned();
        assert!(m.validate().is_err());
        m.clsid = "6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A1G".to_owned();
        assert!(m.validate().is_err());
    }

    /// The rules above against the real MakeAppx, when the Windows SDK is installed.
    #[cfg(windows)]
    #[test]
    fn makeappx_agrees_with_validate() {
        let Ok(tools) = crate::SdkTools::locate() else {
            eprintln!("skipped: the Windows SDK (MakeAppx) is not installed");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let cases: Vec<(&str, bool)> = MAKEAPPX_ACCEPTS
            .iter()
            .map(|p| (*p, true))
            .chain(MAKEAPPX_REJECTS.iter().filter(|p| !p.contains('\t')).map(|p| (*p, false)))
            .collect();
        std::thread::scope(|scope| {
            let runs: Vec<_> = cases
                .iter()
                .enumerate()
                .map(|(i, &(publisher, expected))| {
                    let (root, tools) = (root.path(), &tools);
                    scope.spawn(move || {
                        let layout = root.join(format!("layout{i}"));
                        crate::package::write_layout(&layout, &sample()).unwrap();
                        let mut manifest = sample();
                        manifest.publisher = publisher.to_owned();
                        std::fs::write(layout.join("AppxManifest.xml"), manifest.to_xml()).unwrap();
                        let packed = tools.pack(&layout, &root.join(format!("case{i}.msix"))).is_ok();
                        (publisher, expected, packed)
                    })
                })
                .collect();
            for run in runs {
                let (publisher, expected, packed) = run.join().unwrap();
                assert_eq!(packed, expected, "MakeAppx {} {publisher:?}", if packed { "accepts" } else { "rejects" });
            }
        });
    }

    /// The reference files in `packaging/windows/sparse` are this generator's output; run with
    /// `LIGHTER_BLESS=1` to refresh them after an intended change.
    #[test]
    fn packaging_reference_files_are_current() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/windows/sparse");
        let manifest = SparseManifest::new("CN=The Lighter Authors", PackageVersion([1, 0, 0, 0]));
        let expected =
            [("AppxManifest.xml", manifest.to_xml()), ("lighter.exe.manifest", manifest.executable_manifest())];
        for (name, content) in expected {
            let path = dir.join(name);
            if std::env::var_os("LIGHTER_BLESS").is_some_and(|v| v == "1") {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &content).unwrap();
                continue;
            }
            let on_disk = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e} (run with LIGHTER_BLESS=1)", path.display()))
                .replace("\r\n", "\n");
            assert_eq!(on_disk, content, "{} is stale; run with LIGHTER_BLESS=1", path.display());
        }
    }
}
