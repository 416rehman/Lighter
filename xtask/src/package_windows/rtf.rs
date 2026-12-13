//! `LICENSE.rtf`, the installer's license page: what is
//! under which license, then the MIT and Apache texts in full.

use std::fmt::Write as _;

use crate::lock::Tool;

pub struct LicensePage<'a> {
    pub version: &'a str,
    pub mit: &'a str,
    pub apache: &'a str,
    /// The bundled programs (`tools\<name>`) of this architecture.
    pub tools: &'a [&'a Tool],
    /// Where the release, and with it the corresponding source, is published.
    pub release_url: &'a str,
    /// The source assets of this release (`notices::source_asset_names`).
    pub source_assets: &'a [String; 2],
}

impl LicensePage<'_> {
    pub fn rtf(&self) -> String {
        let mut doc = Document::default();
        doc.heading(&format!("Lighter {}", self.version));
        doc.paragraph(
            "Lighter is free software, licensed under the MIT License or the Apache License, Version 2.0, at \
             your option. Both texts follow below.",
        );
        doc.paragraph(
            "Two parts are licensed under the GNU General Public License, version 3 or later (GPL). Lighter runs \
             them as separate programs:",
        );
        doc.bullet(
            "lighter-worker-gpl.exe, which links libimagequant (GPL-3.0-or-later). Its license is in \
             licenses\\lighter-worker-gpl-LICENSE.txt.",
        );
        let mut others = Vec::new();
        for tool in self.tools {
            let line = format!("{} {} (tools\\{}), {}", tool.name, tool.version, tool.name, tool.license);
            if tool.license.contains("GPL") {
                doc.bullet(&format!("{line}."));
            } else {
                others.push(line);
            }
        }
        if !others.is_empty() {
            doc.paragraph(&format!("Other bundled programs: {}.", others.join("; ")));
        }
        doc.paragraph(&format!(
            "The complete corresponding source of this release, including that of every GPL component, is published \
             with it at {} ({} and {}). THIRD_PARTY_NOTICES.txt and the licenses folder in the installation folder \
             hold every third-party notice and license text.",
            self.release_url, self.source_assets[0], self.source_assets[1]
        ));
        doc.heading("MIT License");
        doc.text(self.mit);
        doc.heading("Apache License, Version 2.0");
        doc.text(self.apache);
        doc.finish()
    }
}

/// A small RTF writer: Segoe UI 9 pt, bold headings, paragraphs reflowed so the license control
/// wraps them itself.
#[derive(Default)]
struct Document {
    body: String,
}

impl Document {
    fn heading(&mut self, text: &str) {
        let _ = writeln!(self.body, "\\pard\\sb120\\sa120\\b {}\\b0\\par", escape(text));
    }

    fn paragraph(&mut self, text: &str) {
        let _ = writeln!(self.body, "\\pard\\sa120 {}\\par", escape(text));
    }

    fn bullet(&mut self, text: &str) {
        let _ = writeln!(self.body, "\\pard\\fi-200\\li400\\sa80 \\bullet\\tab {}\\par", escape(text));
    }

    /// Plain text: blank lines separate paragraphs; lines within one are joined.
    fn text(&mut self, text: &str) {
        for block in text.replace("\r\n", "\n").split("\n\n") {
            let joined = block.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
            if !joined.is_empty() {
                self.paragraph(&joined);
            }
        }
    }

    fn finish(self) -> String {
        format!(
            "{{\\rtf1\\ansi\\ansicpg1252\\deff0{{\\fonttbl{{\\f0\\fswiss\\fcharset0 Segoe UI;}}}}\\uc1\\f0\\fs18\n{}}}\n",
            self.body
        )
    }
}

/// RTF text: control characters escaped, anything outside ASCII as `\uN?`.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\tab "),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            c if c.is_ascii_control() => out.push(' '),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{}?", *unit as i16);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, license: &str) -> Tool {
        let text = format!(
            "name = \"{name}\"\ntarget = \"x86_64-pc-windows-msvc\"\nversion = \"1.0\"\nurl = \"https://example.invalid/{name}.zip\"\n\
             sha256 = \"{}\"\nfiles = []\nlicense = \"{license}\"\nsource = \"https://example.invalid/{name}\"\n",
            "0".repeat(64)
        );
        toml::from_str(&text).unwrap()
    }

    #[test]
    fn the_page_names_every_license_and_escapes_rtf() {
        let (ffmpeg, qpdf) = (tool("ffmpeg", "GPL-3.0-or-later"), tool("qpdf", "Apache-2.0"));
        let assets = ["lighter-1.0.0-src.tar.xz".to_owned(), "lighter-1.0.0-third-party-src.tar.xz".to_owned()];
        let page = LicensePage {
            version: "1.0.0",
            mit: "MIT License\n\nCopyright (c) The Lighter Authors\n\nPermission is hereby granted,\nfree of charge {x}",
            apache: "Apache License\r\n\r\n   1. Definitions.\r\n   \"License\" shall mean \\ ©",
            tools: &[&ffmpeg, &qpdf],
            release_url: "https://github.com/lighter-app/lighter/releases/tag/v1.0.0",
            source_assets: &assets,
        };
        let rtf = page.rtf();
        assert!(rtf.starts_with("{\\rtf1\\ansi"));
        assert!(rtf.trim_end().ends_with('}'));
        assert_eq!(
            rtf.matches('{').count() - rtf.matches("\\{").count(),
            rtf.matches('}').count() - rtf.matches("\\}").count()
        );
        assert!(rtf.contains("\\bullet\\tab ffmpeg 1.0 (tools\\\\ffmpeg), GPL-3.0-or-later."), "{rtf}");
        assert!(rtf.contains("Other bundled programs: qpdf 1.0 (tools\\\\qpdf), Apache-2.0."));
        assert!(rtf.contains("Permission is hereby granted, free of charge \\{x\\}\\par"));
        assert!(rtf.contains("1. Definitions. \"License\" shall mean \\\\ \\u169?"));
        assert!(rtf.contains("lighter-1.0.0-third-party-src.tar.xz"));
        assert_eq!(escape("😀"), "\\u-10179?\\u-8704?");
    }
}
