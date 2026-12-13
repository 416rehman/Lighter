//! End-to-end tests of the SVG codec on documents shaped like real editor and hand-written output.

use std::io::Write;
use std::sync::Mutex;

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, NullSink, OutputData, OutputMeta, ParamValue, Preview, ProgressSink,
    ResolvedConfig, common,
};

use super::path::{Path, Seg};
use super::{PATHS, PRECISION, Reference, SVG, dom, render};

const INKSCAPE: &str = r##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!-- Created with Inkscape (http://www.inkscape.org/) -->

<svg
   width="210mm"
   height="297mm"
   viewBox="0 0 210 297"
   version="1.1"
   id="svg5"
   inkscape:version="1.2.2 (b0a8486541, 2022-12-01)"
   sodipodi:docname="drawing.svg"
   xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"
   xmlns:sodipodi="http://sodipodi.sourceforge.net/DTD/sodipodi-0.dtd"
   xmlns:xlink="http://www.w3.org/1999/xlink"
   xmlns="http://www.w3.org/2000/svg"
   xmlns:svg="http://www.w3.org/2000/svg"
   xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
   xmlns:cc="http://creativecommons.org/ns#"
   xmlns:dc="http://purl.org/dc/elements/1.1/">
  <sodipodi:namedview
     id="namedview7"
     pagecolor="#ffffff"
     bordercolor="#666666"
     borderopacity="1.0"
     inkscape:showpageshadow="2"
     inkscape:pageopacity="0.0"
     inkscape:document-units="mm" />
  <defs
     id="defs2">
    <linearGradient
       inkscape:collect="always"
       id="linearGradient1234">
      <stop
         style="stop-color:#ff6600;stop-opacity:1;"
         offset="0"
         id="stop1230" />
      <stop
         style="stop-color:#ff6600;stop-opacity:0;"
         offset="1"
         id="stop1232" />
    </linearGradient>
    <linearGradient
       inkscape:collect="always"
       xlink:href="#linearGradient1234"
       id="linearGradient1236"
       x1="20.5"
       y1="40.25"
       x2="180.75"
       y2="40.25"
       gradientUnits="userSpaceOnUse" />
  </defs>
  <metadata
     id="metadata5">
    <rdf:RDF>
      <cc:Work
         rdf:about="">
        <dc:format>image/svg+xml</dc:format>
        <dc:type
           rdf:resource="http://purl.org/dc/dcmitype/StillImage" />
      </cc:Work>
    </rdf:RDF>
  </metadata>
  <g
     inkscape:label="Layer 1"
     inkscape:groupmode="layer"
     id="layer1">
    <rect
       style="fill:url(#linearGradient1236);fill-opacity:1;stroke:#000000;stroke-width:0.264583;stroke-linecap:butt;stroke-linejoin:miter;stroke-opacity:1"
       id="rect111"
       width="160.25"
       height="60.5"
       x="20.5"
       y="10" />
    <path
       style="fill:#3366cc;fill-opacity:1;stroke:none;stroke-width:0.264583px;stroke-linecap:butt;stroke-linejoin:miter;stroke-opacity:1"
       d="m 30.123456,120.654321 c 10.111111,-20.222222 30.333333,-20.444444 40.555555,0 10.666666,20.777777 30.888888,20.999999 40.111111,0 l 20.123456,0.000001 0,30.123456 -100.913578,0 z"
       id="path222"
       sodipodi:nodetypes="ccccc" />
    <circle
       style="fill:#00aa00;stroke:#004400;stroke-width:1.5"
       id="path333"
       cx="105.00000"
       cy="220.50000"
       r="30.25" />
    <g
       transform="translate(10.5,5.25)"
       id="g444">
      <path
         style="fill:#ff0000"
         d="M 10,250 L 50,250 L 50,280 L 10,280 Z"
         id="path555" />
    </g>
  </g>
</svg>
"##;

const ILLUSTRATOR: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<!-- Generator: Adobe Illustrator 24.0.0, SVG Export Plug-In . SVG Version: 6.00 Build 0)  -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd" [
	<!ENTITY ns_extend "http://ns.adobe.com/Extensibility/1.0/">
	<!ENTITY ns_ai "http://ns.adobe.com/AdobeIllustrator/10.0/">
	<!ENTITY ns_graphs "http://ns.adobe.com/Graphs/1.0/">
	<!ENTITY ns_vars "http://ns.adobe.com/Variables/1.0/">
]>
<svg version="1.1" id="Layer_1" xmlns:x="&ns_extend;" xmlns:i="&ns_ai;" xmlns:graph="&ns_graphs;"
	 xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" x="0px" y="0px" viewBox="0 0 64 64"
	 style="enable-background:new 0 0 64 64;" xml:space="preserve">
<style type="text/css">
	.st0{fill:#FF0000;}
	.st1{fill:none;stroke:#000000;stroke-width:2;stroke-miterlimit:10;}
</style>
<switch>
	<foreignObject requiredExtensions="&ns_ai;" x="0" y="0" width="1" height="1">
		<i:pgfRef  xlink:href="#adobe_illustrator_pgf">
		</i:pgfRef>
	</foreignObject>
	<g i:extraneous="self">
		<circle class="st0" cx="32" cy="32" r="20.5"/>
		<polyline class="st1" points="10.123,50.456 20.789,40.111 30.333,50.999 40.555,40.444 "/>
		<rect x="5" y="5" class="st0" width="10" height="10"/>
	</g>
</switch>
<i:pgf  id="adobe_illustrator_pgf">
	<![CDATA[
	eJzsvWmTHbmRIPh9zPY/vNbx7Lpu1XrdZtiiWbVMbkmVsS1bKSmrbWWlMjvL1hLTCl+rz5c9X6Ttal
	]]>
</i:pgf>
</svg>
"##;

const SPRITES_AND_GRADIENTS: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="120" height="120" viewBox="0 0 120 120">
  <defs>
    <radialGradient id="sunGradientVeryLongName" cx="50%" cy="50%" r="50%">
      <stop offset="0%" stop-color="#FFFF00"/>
      <stop offset="100%" stop-color="#FF8800"/>
    </radialGradient>
    <linearGradient id="unusedGradient"><stop offset="0" stop-color="red"/></linearGradient>
    <symbol id="star" viewBox="0 0 10 10">
      <path d="M5.000,0.000 L6.123,3.456 L9.876,3.456 L6.900,5.600 L8.000,9.500 L5.000,7.200 L2.000,9.500 L3.100,5.600 L0.124,3.456 L3.877,3.456 Z" fill="#336699"/>
    </symbol>
    <clipPath id="clipCircleLongIdentifier"><circle cx="60" cy="60" r="50"/></clipPath>
  </defs>
  <g clip-path="url(#clipCircleLongIdentifier)">
    <rect width="120" height="120" fill="url(#sunGradientVeryLongName)"/>
  </g>
  <use xlink:href="#star" x="10" y="10" width="30" height="30"/>
  <use xlink:href="#star" x="80" y="80" width="30" height="30"/>
</svg>"##;

const TEXT: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100">
  <!-- labels -->
  <text x="10" y="40" font-family="sans-serif" font-size="20" fill="#000000">Hello,   <tspan font-weight="bold">world</tspan>!</text>
  <text x="10" y="80" xml:space="preserve" font-size="16">  two  spaces  </text>
  <rect x="0.5" y="90.25" width="199.125" height="9.5" fill="#808080"/>
</svg>"##;

const SCRIPTED: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" onload="init()">
  <script><![CDATA[ function init() { if (1 < 2) document.getElementById("target").setAttribute("fill", "blue"); } ]]></script>
  <g id="unusedGroupId"><rect id="target" x="10" y="10" width="80" height="80" fill="#ff0000"/></g>
</svg>"##;

const ANIMATED: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
  <circle id="dotLongName" cx="50.123456" cy="50" r="10" fill="#ff0000">
    <animate attributeName="r" values="10;20.5;10" dur="2s" repeatCount="indefinite" begin="0s"/>
    <animate attributeName="fill" values="#ff0000;#0000ff;#ff0000" dur="2s" repeatCount="indefinite"/>
  </circle>
  <rect x="10" y="10" width="20" height="20"><animateTransform attributeName="transform" type="rotate" from="0 20 20" to="360 20 20" dur="3s" repeatCount="indefinite"/></rect>
  <g><path d="M60,60 L90,60 L90,90 Z"><set attributeName="fill" to="blue" begin="dotLongName.click"/></path></g>
</svg>"##;

const STYLED: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
  <style>
    /* theme */
    .a { fill : #FF0000 ; stroke : #000000 }
    g > .b:first-child { fill: blue }
  </style>
  <g><rect class="b" x="0" y="0" width="50" height="50"/><rect class="a" x="50" y="50" width="50" height="50"/></g>
  <foreignObject x="0" y="50" width="50" height="50"><div xmlns="http://www.w3.org/1999/xhtml">  <!-- keep -->  <b>rich</b>   text</div></foreignObject>
</svg>"##;

fn config(intensity: u16) -> ResolvedConfig {
    ResolvedConfig::new().with(common::INTENSITY.key, ParamValue::Enum(intensity))
}

const LOSSLESS: u16 = 0;
const BALANCED: u16 = 1;
const AGGRESSIVE: u16 = 2;

fn run(name: &str, data: &[u8], config: &ResolvedConfig) -> Result<OutputMeta, CodecError> {
    let input = InputSource::from_bytes(name, data.to_vec(), std::env::temp_dir());
    SVG.compress(&input, config, &NullSink)
}

fn output(meta: &OutputMeta) -> &[u8] {
    match &meta.data {
        OutputData::Bytes(b) => b,
        OutputData::File(p) => panic!("unexpected file output {p:?}"),
    }
}

#[test]
fn explicit_png_rasterizes_svg_at_requested_size() {
    let svg =
        br#"<svg width="80" height="40"><rect x="20" width="40" height="40" fill="red" fill-opacity=".5"/></svg>"#;
    let cfg = config(BALANCED).with("format", ParamValue::Enum(crate::FormatChoice::Png.option_index()));
    let out = run("art.svg", svg, &cfg).unwrap();
    assert_eq!(out.extension, "png");
    assert!(out.transformed);
    let png = crate::decode::decode_png(output(&out), crate::decode::DecodeOptions::FIRST_FRAME).unwrap();
    let image = png.picture.first();
    assert_eq!(image.dimensions(), (80, 40));
    assert_eq!(image.get_pixel(0, 0).0[3], 0);
    assert_eq!(image.get_pixel(40, 20).0, [255, 0, 0, 128]);

    let crop = cfg
        .clone()
        .with("resize", ParamValue::Enum(3))
        .with("resize_width", ParamValue::Number(32.0))
        .with("resize_height", ParamValue::Number(32.0));
    let out = run("art.svg", svg, &crop).unwrap();
    let png = crate::decode::decode_png(output(&out), crate::decode::DecodeOptions::FIRST_FRAME).unwrap();
    assert_eq!(png.picture.first().dimensions(), (32, 32));
    assert!(png.picture.first().pixels().all(|p| p.0 == [255, 0, 0, 128]));
    let overwrite = cfg.with("output", ParamValue::Enum(1));
    assert!(run("art.svg", svg, &overwrite).unwrap_err().message().contains("Beside"));
}

#[test]
fn explicit_gif_renders_resized_svg() {
    let cfg = config(LOSSLESS)
        .with("format", ParamValue::Enum(crate::FormatChoice::Gif.option_index()))
        .with("resize", ParamValue::Enum(1))
        .with("resize_percent", ParamValue::Number(60.0));
    let svg = br#"<svg width="100" height="40"><rect width="50" height="40" fill="red"/></svg>"#;
    let out = run("art.svg", svg, &cfg).unwrap();
    assert!(out.transformed);
    assert_eq!(out.extension, "gif");
    let (back, _) =
        crate::decode::decode(crate::ImageFormat::Gif, output(&out), crate::decode::DecodeOptions::FULL).unwrap();
    assert_eq!(back.first().dimensions(), (60, 24));
    assert_eq!(back.first().get_pixel(0, 0).0, [255, 0, 0, 255]);
    assert_eq!(back.first().get_pixel(59, 0).0, [0; 4]);
}

#[test]
fn incompatible_image_default_keeps_svg_as_vector() {
    let cfg = config(BALANCED).with("format", ParamValue::Enum(crate::FormatChoice::Jpeg.option_index()));
    let out = run("art.svg", br#"<svg width="8" height="8"><circle r="5"/></svg>"#, &cfg).unwrap();
    assert_eq!(out.extension, "svg");
    assert!(out.notes.iter().any(|n| n.contains("PNG")));
}

fn optimize(src: &str, intensity: u16) -> (String, OutputMeta) {
    let meta = run("test.svg", src.as_bytes(), &config(intensity)).expect("optimizes");
    let text = String::from_utf8(output(&meta).to_vec()).expect("UTF-8 output");
    (text, meta)
}

/// SSIMULACRA2 of `optimized` against `original` (100 when the renders match).
fn similarity(original: &str, optimized: &str) -> f32 {
    let tree = render::parse(original).expect("original renders");
    let (reference, _) = Reference::build(&tree).expect("reference");
    reference.score(optimized, false, 0.0).expect("optimized renders at the same size")
}

fn assert_good(original: &str, optimized: &str, floor: f32) {
    dom::parse(optimized).expect("output is well-formed SVG");
    assert!(optimized.len() < original.len(), "not smaller: {} >= {}", optimized.len(), original.len());
    let score = similarity(original, optimized);
    assert!(score >= floor, "score {score} below {floor}\n{optimized}");
}

#[test]
fn inkscape_document() {
    let (out, meta) = optimize(INKSCAPE, BALANCED);
    assert_good(INKSCAPE, &out, 90.0);
    for gone in ["inkscape", "sodipodi", "metadata", "rdf:", "dc:", "<!--", "xmlns:svg", "version=", "stop1230", "svg5"]
    {
        assert!(!out.contains(gone), "{gone} survived:\n{out}");
    }
    // Style declarations become attributes, those restating defaults go, stroke widths keep
    // three significant digits.
    for gone in
        ["style=", "fill-opacity", "stroke-linecap", "stroke-opacity", "stroke:none", "0.264583", "offset=\"0\""]
    {
        assert!(!out.contains(gone), "{gone} survived:\n{out}");
    }
    assert!(out.contains("stroke-width=\".265\"") && out.contains("offset=\"1\""), "{out}");
    assert!(meta.ssimulacra2.is_some_and(|s| s >= 90.0));
    assert_eq!((meta.width, meta.height), (Some(794), Some(1123)));
    assert!(out.len() * 3 < INKSCAPE.len(), "{} vs {}:\n{out}", out.len(), INKSCAPE.len());
}

#[test]
fn illustrator_document() {
    let (out, _) = optimize(ILLUSTRATOR, BALANCED);
    assert_good(ILLUSTRATOR, &out, 90.0);
    for gone in
        ["i:pgf", "foreignObject", "switch", "enable-background", "xml:space", "Generator", "DOCTYPE", "xmlns:x="]
    {
        assert!(!out.contains(gone), "{gone} survived:\n{out}");
    }
    assert!(out.contains(".st0{fill:red}"), "{out}");
}

#[test]
fn references_are_rewritten_and_unused_defs_dropped() {
    let (out, _) = optimize(SPRITES_AND_GRADIENTS, BALANCED);
    assert_good(SPRITES_AND_GRADIENTS, &out, 90.0);
    assert!(!out.contains("unusedGradient") && !out.contains("LongName") && !out.contains("LongIdentifier"), "{out}");
    // Symbols are addressable from other documents (`sprite.svg#star`): their ids stay.
    assert!(out.contains(r#"id="star""#), "{out}");
}

#[test]
fn text_is_untouched() {
    let (out, _) = optimize(TEXT, BALANCED);
    assert_good(TEXT, &out, 90.0);
    assert!(out.contains("Hello,   <tspan font-weight=\"bold\">world</tspan>!"), "{out}");
    assert!(out.contains(r#"xml:space="preserve""#) && out.contains(">  two  spaces  <"), "{out}");
}

#[test]
fn scripts_keep_everything_they_may_touch() {
    let (out, _) = optimize(SCRIPTED, BALANCED);
    dom::parse(&out).unwrap();
    assert!(out.contains("if (1 < 2) document.getElementById(\"target\")"), "{out}");
    assert!(
        out.contains(r#"id="target""#) && out.contains(r#"id="unusedGroupId""#) && out.contains("onload=\"init()\""),
        "{out}"
    );
}

#[test]
fn animations_are_untouched() {
    let (out, _) = optimize(ANIMATED, BALANCED);
    assert_good(ANIMATED, &out, 90.0);
    for kept in [
        r#"attributeName="r" values="10;20.5;10""#,
        r##"values="#ff0000;#0000ff;#ff0000""##,
        r#"from="0 20 20" to="360 20 20""#,
        r#"begin="dotLongName.click""#,
        r#"id="dotLongName""#,
        "<rect",
    ] {
        assert!(out.contains(kept), "{kept} changed:\n{out}");
    }
}

#[test]
fn stylesheets_are_minified_and_respected() {
    let (out, _) = optimize(STYLED, BALANCED);
    assert_good(STYLED, &out, 90.0);
    assert!(out.contains(".a{fill:red;stroke:#000}g>.b:first-child{fill:blue}"), "{out}");
    // `g > .b:first-child` depends on the group: it must survive.
    assert!(out.contains("<g><path class=\"b\""), "{out}");
    assert!(
        out.contains("<div xmlns=\"http://www.w3.org/1999/xhtml\">  <!-- keep -->  <b>rich</b>   text</div>"),
        "{out}"
    );
}

#[test]
fn editor_prefixes_used_by_foreign_content_stay_declared() {
    let src = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape" viewBox="0 0 10 10" inkscape:version="1.0"><rect width="10" height="10" fill="#ff0000" inkscape:label="bg"/><foreignObject width="10" height="10"><div xmlns="http://www.w3.org/1999/xhtml" inkscape:note="kept">x</div></foreignObject></svg>"##;
    let (out, _) = optimize(src, BALANCED);
    dom::parse(&out).expect("well-formed");
    assert!(out.contains("xmlns:inkscape") && out.contains(r#"inkscape:note="kept""#), "{out}");
    assert!(!out.contains("inkscape:label") && !out.contains("inkscape:version"), "{out}");
}

#[test]
fn style_sheet_selectors_are_respected() {
    // Attribute selectors read attributes as written.
    let src = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><style>[fill="#ff0000"]{stroke:#00f;stroke-width:4}</style><g fill="#ff0000"><rect x="10" y="10" width="30.000" height="30" fill="#ff0000"/></g><path id="longIdentifier" d="M50 50h20v20z"/></svg>"##;
    let (out, _) = optimize(src, BALANCED);
    assert_good(src, &out, 90.0);
    assert_eq!(out.matches(r##" fill="#ff0000""##).count(), 2, "{out}");
    assert!(out.contains("longIdentifier"), "{out}");
    // Type selectors inside :is() and with namespaces keep their elements.
    for sheet in [":is(rect){fill:red}", "svg|rect{fill:red}", ":not(g)>rect{fill:red}"] {
        let src = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><style>@namespace svg url(http://www.w3.org/2000/svg);{sheet}</style><rect x="10.0" y="10.0" width="80.0" height="80.0"/></svg>"#
        );
        let (out, _) = optimize(&src, BALANCED);
        assert!(out.contains("<rect"), "{sheet}: {out}");
    }
}

#[test]
fn paint_server_transforms_are_rewritten_exactly() {
    let src = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><linearGradient id="g" gradientTransform="matrix(1,0,0,1,10,0)"><stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/></linearGradient><pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse" patternTransform="matrix(1 0 0 1 0 0)"><circle cx="5" cy="5" r="4"/></pattern><rect width="50" height="100" fill="url(#g)"/><rect x="50" width="50" height="100" fill="url(#p)"/></svg>"##;
    let (out, meta) = optimize(src, LOSSLESS);
    assert_eq!(meta.ssimulacra2, Some(100.0));
    assert!(out.contains(r#"gradientTransform="translate(10)""#) && !out.contains("patternTransform"), "{out}");
}

#[test]
fn fonts_and_animations_in_defs_survive() {
    let src = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><defs><font-face font-family="Custom"><font-face-src><font-face-uri href="font.svg#f"/></font-face-src></font-face><color-profile name="print" href="p.icc"/><set href="#r" attributeName="fill" to="blue" begin="1s"/><linearGradient id="unused"/></defs><rect id="r" width="100" height="100"/></svg>"##;
    let (out, _) = optimize(src, BALANCED);
    assert!(out.contains("<font-face") && out.contains("<color-profile") && out.contains("<set"), "{out}");
    assert!(!out.contains("unused"), "{out}");
}

#[test]
fn lossless_keeps_geometry_exact() {
    let (out, meta) = optimize(INKSCAPE, LOSSLESS);
    assert_eq!(meta.ssimulacra2, Some(100.0));
    assert!(out.len() < INKSCAPE.len() / 2, "{out}");
    let original = dom::parse(INKSCAPE).unwrap();
    let optimized = dom::parse(&out).unwrap();
    let find = |doc: &dom::Document<'_>| {
        let mut d = None;
        doc.root.walk(&mut |e| {
            if e.is("path") && e.attr("d").is_some_and(|d| d.contains("30.123456")) {
                d = e.attr("d").map(str::to_owned);
            }
        });
        d.expect("path survives")
    };
    let points = |d: &str| -> Vec<(f64, f64)> {
        Path::parse(d)
            .unwrap()
            .segs
            .iter()
            .filter_map(|s| match *s {
                Seg::Move(p) | Seg::Line(p) | Seg::Cubic(_, _, p) => Some((p.x, p.y)),
                _ => None,
            })
            .collect()
    };
    let (a, b) = (points(&find(&original)), points(&find(&optimized)));
    assert_eq!(a.len(), b.len());
    for (p, q) in a.iter().zip(&b) {
        assert!((p.0 - q.0).abs() < 1e-9 && (p.1 - q.1).abs() < 1e-9, "{p:?} != {q:?}");
    }
}

#[test]
fn precision_is_respected() {
    let src = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><path d="M10.123456 20.654321C30.111111 5.999999 60.444444 5.333333 90.987654 20.5L90.25 80.75Z" fill="#123456"/><circle cx="50.55555" cy="60.44444" r="10.98765"/></svg>"##;
    let decimals = |out: &str, max: usize| {
        for token in out.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
            if let Some((_, frac)) = token.split_once('.') {
                assert!(frac.len() <= max, "{token} has more than {max} decimals in {out}");
            }
        }
    };
    let (two, _) = optimize(src, BALANCED);
    decimals(&two.replace("viewBox=\"0 0 100 100\"", ""), 2);
    let four = run("a.svg", src.as_bytes(), &config(BALANCED).with(PRECISION.key, ParamValue::Number(4.0))).unwrap();
    let four = String::from_utf8(output(&four).to_vec()).unwrap();
    decimals(&four, 4);
    assert!(four.len() > two.len());
    assert!(similarity(src, &two) >= 90.0);
}

#[test]
fn simplification_shrinks_dense_paths() {
    let mut d = String::from("M0 50");
    for i in 1..=400 {
        let x = f64::from(i) * 0.25;
        d.push_str(&format!(" L{x:.4} {:.4}", 50.0 + (x / 10.0).sin() * 30.0));
    }
    let src = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><path d="{d}" fill="none" stroke="#000" stroke-width="0.5"/></svg>"##
    );
    let (simplified, _) = optimize(&src, BALANCED);
    let keep = run("a.svg", src.as_bytes(), &config(BALANCED).with(PATHS.key, ParamValue::Enum(1))).unwrap();
    let keep = String::from_utf8(output(&keep).to_vec()).unwrap();
    assert!(simplified.len() < keep.len(), "{} vs {}", simplified.len(), keep.len());
    assert!(similarity(&src, &simplified) >= 90.0);
}

#[test]
fn aggressive_drops_titles_and_stays_close() {
    let src = INKSCAPE.replace("<defs", "<title>Drawing</title><desc>A test drawing</desc><defs");
    let (out, meta) = optimize(&src, AGGRESSIVE);
    assert!(!out.contains("<title>") && !out.contains("<desc>"), "{out}");
    assert!(meta.ssimulacra2.is_some_and(|s| s >= 80.0));
    let (balanced, _) = optimize(&src, BALANCED);
    assert!(balanced.contains("<title>Drawing</title>"));
    assert!(out.len() <= balanced.len());
}

#[test]
fn metadata_keep_keeps_comments_and_metadata() {
    let meta =
        run("a.svg", INKSCAPE.as_bytes(), &config(BALANCED).with(common::METADATA.key, ParamValue::Enum(1))).unwrap();
    let out = String::from_utf8(output(&meta).to_vec()).unwrap();
    assert!(
        out.contains("<!-- Created with Inkscape") && out.contains("<metadata") && out.contains("inkscape:label"),
        "{out}"
    );
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn gunzip(data: &[u8]) -> String {
    use std::io::Read;
    let mut s = String::new();
    flate2::read::GzDecoder::new(data).read_to_string(&mut s).unwrap();
    s
}

#[test]
fn svgz_round_trips() {
    let packed = gzip(INKSCAPE.as_bytes());
    let meta = run("drawing.svgz", &packed, &config(BALANCED)).unwrap();
    assert_eq!(meta.extension, "svgz");
    let out = output(&meta);
    assert!(out.starts_with(&[0x1f, 0x8b]));
    assert!(out.len() < packed.len());
    let text = gunzip(out);
    assert_good(INKSCAPE, &text, 90.0);
    assert_eq!(SVG.sniff(&packed[..packed.len().min(4096)]), 230);
}

#[test]
fn malformed_input_is_corrupt() {
    for bad in [
        &b"<svg xmlns='http://www.w3.org/2000/svg'><g></svg>"[..],
        b"<svg xmlns='http://www.w3.org/2000/svg'><path d='M0 0'",
        b"\xff\xfe\x00\x00garbage",
        b"<svg xmlns='http://www.w3.org/2000/svg'>\xc3\x28</svg>",
    ] {
        let r = run("bad.svg", bad, &config(BALANCED));
        assert!(matches!(r, Err(CodecError::Corrupt(_))), "{:?} gave {r:?}", String::from_utf8_lossy(bad));
    }
    let truncated = gzip(INKSCAPE.as_bytes());
    let r = run("bad.svgz", &truncated[..truncated.len() / 2], &config(BALANCED));
    assert!(matches!(r, Err(CodecError::Corrupt(_))), "{r:?}");
    assert!(matches!(run("a.svg", b"<html><body/></html>", &config(BALANCED)), Err(CodecError::Unsupported(_))));
}

#[test]
fn hostile_input_is_contained() {
    let laughs = r#"<?xml version="1.0"?><!DOCTYPE svg [
<!ENTITY a "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa">
<!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;">
<!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;">
<!ENTITY d "&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;">
<!ENTITY e "&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;">
]><svg xmlns="http://www.w3.org/2000/svg"><text>&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;</text></svg>"#;
    assert!(matches!(run("bomb.svg", laughs.as_bytes(), &config(BALANCED)), Err(CodecError::LimitExceeded(_))));

    let zeros = vec![b' '; 64 << 20];
    let mut doc = b"<svg xmlns='http://www.w3.org/2000/svg'>".to_vec();
    doc.extend_from_slice(&zeros);
    doc.extend_from_slice(b"</svg>");
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(&doc).unwrap();
    let packed = e.finish().unwrap();
    assert!(matches!(run("bomb.svgz", &packed, &config(BALANCED)), Err(CodecError::LimitExceeded(_))));

    let huge = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><path d="M0 0L1e308 1e308L-1e308 5Z"/><path d="M0 0L1e999 0"/><rect width="1e400" height="10"/><circle r="99999999999999999999999999999" transform="scale(1e300)"/><polygon points="1e308,0 0,1e308 -1e308,-1e308"/></svg>"#;
    let (out, _) = optimize(huge, AGGRESSIVE);
    dom::parse(&out).unwrap();

    let mut uses = String::from(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 10 10"><defs><g id="a0"><rect width="1" height="1"/></g>"#,
    );
    for i in 1..12 {
        uses.push_str(&format!(r##"<g id="a{i}">"##));
        for _ in 0..10 {
            uses.push_str(&format!(r##"<use xlink:href="#a{}"/>"##, i - 1));
        }
        uses.push_str("</g>");
    }
    uses.push_str(r##"</defs><use xlink:href="#a11"/></svg>"##);
    let meta = run("uses.svg", uses.as_bytes(), &config(BALANCED)).unwrap();
    assert!(meta.notes.iter().any(|n| n.contains("not render-verified")), "{:?}", meta.notes);
}

/// Documents that would make the renderer allocate without bound or run for hours are optimized
/// structurally, never rendered.
#[test]
fn hostile_renders_are_refused() {
    let tile = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><pattern id="p" width="1" height="1" patternUnits="userSpaceOnUse" patternTransform="scale(100000)"><rect width="1" height="1"/></pattern><rect width="10" height="10" fill="url(#p)"/></svg>"##;
    let region = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><filter id="f" x="-5000%" y="-5000%" width="10000%" height="10000%"><feGaussianBlur stdDeviation="1"/><feOffset dx="1"/><feMorphology radius="2"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"##;
    let paths: String = (0..100).map(|_| r#"<rect width="10" height="10"/>"#).collect();
    let fills: String = (0..3000).map(|_| r##"<rect width="10" height="10" fill="url(#p)"/>"##).collect();
    let fan_out = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse">{paths}</pattern>{fills}</svg>"##
    );
    let inner = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1"/></svg>"#;
    let rects = inner.replace("<rect width=\"1\" height=\"1\"/>", &r#"<rect width="1" height="1"/>"#.repeat(30_000));
    let data = format!("data:image/svg+xml;base64,{}", base64(rects.as_bytes()));
    let images: String = (0..100).map(|_| r##"<use href="#i"/>"##).collect();
    let embedded = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><image id="i" width="10" height="10" href="{data}"/>{images}</svg>"##
    );
    for doc in [tile, region, &fan_out, &embedded] {
        let (out, meta) = optimize(doc, BALANCED);
        dom::parse(&out).unwrap();
        assert!(meta.notes.iter().any(|n| n.contains("not render-verified")), "{:?}", meta.notes);
        assert!(meta.ssimulacra2.is_none());
    }
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[derive(Default)]
struct Capture {
    previews: Mutex<Vec<(u32, u32, usize)>>,
}

impl ProgressSink for Capture {
    fn progress(&self, _percent: u8) {}
    fn preview(&self, preview: Preview<'_>) {
        if let Preview::Rgba { width, height, pixels } = preview {
            self.previews.lock().unwrap().push((width, height, pixels.len()));
        }
    }
}

fn previews(config: &ResolvedConfig) -> Vec<(u32, u32, usize)> {
    let sink = Capture::default();
    let input = InputSource::from_bytes("a.svg", INKSCAPE.as_bytes().to_vec(), std::env::temp_dir());
    SVG.compress(&input, config, &sink).unwrap();
    sink.previews.into_inner().unwrap()
}

#[test]
fn previews_follow_the_requested_size() {
    for edge in [64, 512, 1536] {
        let sent = previews(&config(BALANCED).with(common::reserved::PREVIEW_PX, ParamValue::Number(f64::from(edge))));
        assert_eq!(sent.len(), 1);
        let (w, h, len) = sent[0];
        // 794×1123 px.
        assert_eq!((w.max(h), w), (edge, (794.0 * f64::from(edge) / 1123.0).round() as u32));
        assert_eq!(len, (w * h * 4) as usize);
    }
    // Headless runs ask for none and pay nothing.
    assert!(previews(&config(BALANCED)).is_empty());
}

#[test]
fn already_minimal_input_is_returned_unchanged() {
    let src = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"><path d="M0 0h9v9z"/></svg>"#;
    let (out, _) = optimize(src, BALANCED);
    assert_eq!(out, src);
}

#[test]
fn documents_without_namespace_stay_that_way() {
    let src = r##"<svg viewBox="0 0 100 100" width="100" height="100"><rect x="10.000" y="10.000" width="80.000" height="80.000" fill="#ff0000"/></svg>"##;
    let (out, meta) = optimize(src, BALANCED);
    assert!(!out.contains("xmlns"), "{out}");
    assert!(out.len() < src.len());
    assert!(meta.ssimulacra2.is_some());
}

#[test]
fn quality_search_lowers_precision() {
    let src = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><path d="M10.123456 20.654321C30.111111 5.999999 60.444444 5.333333 90.987654 20.5L90.25 80.75Z"/></svg>"#;
    let high =
        run("a.svg", src.as_bytes(), &config(BALANCED).with(common::reserved::QUALITY, ParamValue::Number(100.0)))
            .unwrap();
    let low = run("a.svg", src.as_bytes(), &config(BALANCED).with(common::reserved::QUALITY, ParamValue::Number(10.0)))
        .unwrap();
    assert!(output(&low).len() < output(&high).len());
}

#[test]
fn registered_and_routed_by_the_registry() {
    let registry = lighter_registry::Registry::builtin();
    let info = registry.codec_by_id("svg").expect("the SVG codec is registered");
    assert_eq!(info.plugin.extensions(), &["svg", "svgz"]);
    assert_eq!(registry.group(info.group).map(|g| g.id), Some(lighter_plugin_sdk::groups::IMAGES));
    let routed = registry.sniff(INKSCAPE.as_bytes(), "drawing.svg").map(|c| c.plugin.id());
    assert_eq!(routed, Some("svg"));
    let routed = registry.sniff(&gzip(ILLUSTRATOR.as_bytes()), "icon.svgz").map(|c| c.plugin.id());
    assert_eq!(routed, Some("svg"));
}

/// Damaged copies of the fixtures (truncated, bytes replaced with markup characters, spans
/// repeated) are rejected or optimized, never a panic, and every output is well-formed.
#[test]
fn damaged_documents_never_panic() {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n.max(1) as u64) as usize
    };
    const MARKUP: &[u8] = b"<>/\"'=&;#:-.0123456789eE \nMLHVCSQTAZmlhvcsqtaz(),%";
    let fixtures = [INKSCAPE, ILLUSTRATOR, SPRITES_AND_GRADIENTS, TEXT, SCRIPTED, ANIMATED, STYLED];
    for round in 0..42 {
        let mut doc = fixtures[round % fixtures.len()].as_bytes().to_vec();
        for _ in 0..1 + next(4) {
            let at = next(doc.len());
            match next(3) {
                0 => doc.truncate(at.max(1)),
                1 => doc[at] = MARKUP[next(MARKUP.len())],
                _ => {
                    let end = (at + next(64)).min(doc.len());
                    let span = doc[at..end].to_vec();
                    doc.splice(at..at, span);
                }
            }
        }
        let intensity = [LOSSLESS, BALANCED, AGGRESSIVE][round % 3];
        if let Ok(meta) = run("damaged.svg", &doc, &config(intensity)) {
            let out = std::str::from_utf8(output(&meta)).expect("UTF-8 output");
            dom::parse(out).unwrap_or_else(|e| panic!("round {round}: malformed output {e:?}\n{out}"));
        }
    }
}
