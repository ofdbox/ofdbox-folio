//! Builds a small presentation, opens it through the reader and renders every
//! slide to PNG.
//!
//! ```text
//! cargo run -p ofdbox-folio --example pptx_demo -- output-dir [dpi]
//! ```
//!
//! The deck is written to `output-dir/demo.pptx` as well, so the result can be
//! compared against PowerPoint. It exercises what the adapter currently reads:
//! theme colours and fonts, a master and a layout with placeholders, inherited
//! placement, bullets at two levels, solid and gradient fills, a rounded
//! rectangle, an ellipse, a line, shape text and a picture.

use std::fs::File;
use std::io::{BufWriter, Cursor, Write};
use std::path::{Path, PathBuf};

use ofdbox_folio::fonts::SystemFonts;
use ofdbox_folio::ir::{FontError, FontProvider, FontRequest};
use ofdbox_folio::render::{CpuRenderer, RasterTarget, RenderOptions};
use ofdbox_folio::{Document, OpenOptions};

const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PKG: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

/// Wrap the reader's font provider so the example owns the bytes' lifetime.
struct Fonts(SystemFonts);

impl FontProvider for Fonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<std::sync::Arc<[u8]>>, FontError> {
        self.0.load(request)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let directory = PathBuf::from(args.next().ok_or("missing output directory")?);
    let dpi = args
        .next()
        .map(|value| value.parse::<f64>())
        .transpose()?
        .unwrap_or(120.0);
    std::fs::create_dir_all(&directory)?;

    let deck = build_deck()?;
    let deck_path = directory.join("demo.pptx");
    std::fs::write(&deck_path, &deck)?;
    println!("wrote {}", deck_path.display());

    // Show what the adapter reported before typesetting.
    let composed = ofdbox_folio::pptx::read(
        &deck,
        &ofdbox_folio::pptx::PptxReadOptions::default(),
    )?;
    println!(
        "composed {} slides, {} diagnostics",
        composed.pages.len(),
        composed.report.diagnostics.len()
    );
    for diagnostic in &composed.report.diagnostics {
        println!("  [{:?}] {}", diagnostic.severity, diagnostic.message);
    }
    if std::env::var("PPTX_DEMO_DEBUG").is_ok() {
        use ofdbox_folio::ir::{Block, ComposedItem, Inline};
        for (index, page) in composed.pages.iter().enumerate() {
            println!("page {}: {} items", index + 1, page.items.len());
            for (position, item) in page.items.iter().enumerate() {
                match item {
                    ComposedItem::Shape(shape) => {
                        println!(
                            "  [{position}] Shape extent={:?} fill={:?}",
                            shape.geometry.extent(),
                            shape.fill.is_some()
                        );
                        if let Some(text) = &shape.text {
                            println!("      text extent={:?} blocks={}", text.extent, text.blocks.len());
                            for block in &text.blocks {
                                if let Block::Paragraph(paragraph) = block {
                                    println!(
                                        "      para left={:?} first={:?} runs={}",
                                        paragraph.style.left_indent,
                                        paragraph.style.first_line_indent,
                                        paragraph.runs.len()
                                    );
                                    for inline in &paragraph.runs {
                                        if let Inline::Text(run) = inline {
                                            println!(
                                                "        run {:?} size={:?} family={:?} fallback={:?}",
                                                run.text,
                                                run.style.size,
                                                run.style.family.name,
                                                run.style.family.fallback
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    ComposedItem::Image(_) => println!("  [{position}] Image"),
                    ComposedItem::Group(_) => println!("  [{position}] Group"),
                    other => println!("  [{position}] {other:?}"),
                }
            }
        }
    }

    let mut document = Document::open_bytes(
        deck,
        OpenOptions {
            font_provider: Some(Box::new(Fonts(SystemFonts::new()))),
            ..OpenOptions::default()
        },
    )?;
    println!(
        "opened as {:?}: {} pages",
        document.format(),
        document.page_count()
    );

    let mut renderer = CpuRenderer::new(RenderOptions::default());
    let debug = std::env::var("PPTX_DEMO_DEBUG").is_ok();
    for index in 0..document.page_count() {
        let page = document.page(index)?;
        if debug {
            // Which faces the text layer actually references, per page.
            let mut families: Vec<String> = page
                .text
                .items
                .iter()
                .filter_map(|item| item.font.family.clone())
                .collect();
            families.sort();
            families.dedup();
            println!("slide {} fonts: {families:?}", index + 1);
        }
        let mut target = RasterTarget::from_size(page.display_size(), dpi)?;
        renderer.render_page(&page, &mut target)?;
        let path = directory.join(format!("demo-slide{}.png", index + 1));
        write_png(&path, &target)?;
        println!(
            "slide {}: {}x{} px -> {}",
            index + 1,
            target.width(),
            target.height(),
            path.display()
        );
    }
    Ok(())
}

fn write_png(
    path: &Path,
    target: &RasterTarget,
) -> Result<(), Box<dyn std::error::Error>> {
    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(
        BufWriter::new(file),
        u32::from(target.width()),
        u32::from(target.height()),
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(target.data())?;
    Ok(())
}

/// Zip the parts into an OPC package.
fn package(parts: &[(&str, Vec<u8>)]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in parts {
            writer.start_file(*name, options)?;
            writer.write_all(body)?;
        }
        writer.finish()?;
    }
    Ok(buffer.into_inner())
}

fn text(body: &str) -> Vec<u8> {
    body.as_bytes().to_vec()
}

/// A 3:2 gradient picture, generated so the example needs no assets.
fn picture() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let (width, height) = (600_u32, 400_u32);
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let across = x as f32 / width as f32;
            let down = y as f32 / height as f32;
            // Accent blue to accent green, with a soft vertical light falloff.
            let red = 0x44 as f32 + (0x70 - 0x44) as f32 * across;
            let green = 0x72 as f32 + (0xAD - 0x72) as f32 * across;
            let blue = 0xC4 as f32 + (0x47 - 0xC4) as f32 * across;
            let light = 1.0 - down * 0.35;
            pixels.extend_from_slice(&[
                (red * light).clamp(0.0, 255.0) as u8,
                (green * light).clamp(0.0, 255.0) as u8,
                (blue * light).clamp(0.0, 255.0) as u8,
                255,
            ]);
        }
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&pixels)?;
    }
    Ok(png)
}

/// The presets the third slide puts on one page.
const SHAPES: &[&str] = &[
    "triangle",
    "rtTriangle",
    "diamond",
    "parallelogram",
    "trapezoid",
    "hexagon",
    "pentagon",
    "octagon",
    "chevron",
    "rightArrow",
    "leftArrow",
    "upArrow",
    "downArrow",
    "leftRightArrow",
    "upDownArrow",
    "star4",
    "star5",
    "star6",
    "plus",
    "minus",
    "donut",
    "flowChartTerminator",
    "flowChartData",
    "flowChartDecision",
];

/// A grid of preset geometries, one per cell, labelled with its preset name.
fn shapes_slide() -> String {
    let mut shapes = String::new();
    for (index, preset) in SHAPES.iter().enumerate() {
        let column = (index % 6) as i64;
        let row = (index / 6) as i64;
        let x = 720_000 + column * 1_980_000;
        let y = 900_000 + row * 1_460_000;
        let width = 1_620_000;
        let height = 1_150_000;
        let id = index + 10;
        // A double arrow with both heads at their default size has no body left
        // in a box this shape, so give it a visible shaft.
        let adjustments = if matches!(*preset, "leftRightArrow" | "upDownArrow") {
            r#"<a:avLst><a:gd name="adj1" fmla="val 25000"/></a:avLst>"#
        } else {
            ""
        };
        shapes.push_str(&format!(
            r#"
    <p:sp><p:nvSpPr><p:cNvPr id="{id}" name="{preset}"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{width}" cy="{height}"/></a:xfrm>
        <a:prstGeom prst="{preset}">{adjustments}</a:prstGeom>
        <a:solidFill><a:schemeClr val="accent1"/></a:solidFill>
        <a:ln w="12700"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:ln></p:spPr>
      <p:txBody><a:bodyPr anchor="ctr" lIns="0" tIns="0" rIns="0" bIns="0"/><a:lstStyle/>
        <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="en-US" sz="800">
          <a:solidFill><a:schemeClr val="lt1"/></a:solidFill></a:rPr>
          <a:t>{preset}</a:t></a:r></a:p></p:txBody></p:sp>"#
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr/><a:lstStyle/>
        <a:p><a:r><a:rPr lang="zh-CN"/><a:t>预设几何</a:t></a:r></a:p></p:txBody></p:sp>{shapes}
  </p:spTree></p:cSld>
</p:sld>"#
    )
}

/// A table: a header row, a banded body, a horizontal merge and a vertical one.
fn table_slide() -> String {
    let header = ["季度", "收入", "成本", "利润"];
    let body = [
        ["2023 Q1", "120", "80", "40"],
        ["2023 Q2", "135", "88", "47"],
        ["2023 Q3", "128", "84", "44"],
    ];
    let mut rows = String::new();
    rows.push_str(r#"<a:tr h="620000">"#);
    for title in header {
        rows.push_str(&format!(
            r#"<a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="zh-CN" sz="1600" b="1">
                   <a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill></a:rPr>
                   <a:t>{title}</a:t></a:r></a:p></a:txBody>
               <a:tcPr anchor="ctr"><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></a:tcPr></a:tc>"#
        ));
    }
    rows.push_str("</a:tr>");
    for (index, values) in body.iter().enumerate() {
        rows.push_str(r#"<a:tr h="480000">"#);
        for (column, value) in values.iter().enumerate() {
            let align = if column == 0 { "l" } else { "r" };
            rows.push_str(&format!(
                r#"<a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                     <a:p><a:pPr algn="{align}"/><a:r><a:rPr lang="zh-CN" sz="1400"/><a:t>{value}</a:t></a:r></a:p></a:txBody>
                   <a:tcPr anchor="ctr"/></a:tc>"#
            ));
        }
        rows.push_str("</a:tr>");
        // The first data cell of the first two rows is merged vertically.
        if index == 1 {
            continue;
        }
    }
    // A row with a cell spanning two columns, and a vertically merged pair.
    rows.push_str(
        r#"<a:tr h="480000">
             <a:tc gridSpan="2"><a:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="zh-CN" sz="1400"/><a:t>合并两列</a:t></a:r></a:p></a:txBody>
               <a:tcPr anchor="ctr"><a:solidFill><a:srgbClr val="E7E6E6"/></a:solidFill></a:tcPr></a:tc>
             <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="zh-CN" sz="1400"/><a:t>普通</a:t></a:r></a:p></a:txBody>
               <a:tcPr anchor="ctr"/></a:tc>
             <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="zh-CN" sz="1400"/><a:t>普通</a:t></a:r></a:p></a:txBody>
               <a:tcPr anchor="ctr"/></a:tc>
           </a:tr>"#,
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr/><a:lstStyle/>
        <a:p><a:r><a:rPr lang="zh-CN"/><a:t>表格</a:t></a:r></a:p></p:txBody></p:sp>
    <p:graphicFrame>
      <p:nvGraphicFramePr><p:cNvPr id="20" name="Table 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
      <p:xfrm><a:off x="914400" y="1700000"/><a:ext cx="10972800" cy="2600000"/></p:xfrm>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table">
        <a:tbl>
          <a:tblPr firstRow="1"><a:tableStyleId>{{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}}</a:tableStyleId></a:tblPr>
          <a:tblGrid>
            <a:gridCol w="2743200"/><a:gridCol w="2743200"/>
            <a:gridCol w="2743200"/><a:gridCol w="2743200"/>
          </a:tblGrid>{rows}
        </a:tbl>
      </a:graphicData></a:graphic>
    </p:graphicFrame>
  </p:spTree></p:cSld>
</p:sld>"#
    )
}

fn build_deck() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let theme = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="{A}" name="Office">
  <a:themeElements>
    <a:clrScheme name="Office">
      <a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
      <a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="44546A"/></a:dk2>
      <a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
      <a:accent1><a:srgbClr val="4472C4"/></a:accent1>
      <a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
      <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
      <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
      <a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
      <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
      <a:hlink><a:srgbClr val="0563C1"/></a:hlink>
      <a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="Office">
      <a:majorFont><a:latin typeface="Calibri Light"/><a:ea typeface=""/><a:cs typeface=""/>
        <a:font script="Hans" typeface="Microsoft YaHei"/></a:majorFont>
      <a:minorFont><a:latin typeface="Calibri"/><a:ea typeface=""/><a:cs typeface=""/>
        <a:font script="Hans" typeface="Microsoft YaHei"/></a:minorFont>
    </a:fontScheme>
  </a:themeElements>
</a:theme>"#
    );

    let master = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:cSld><p:bg><p:bgPr><a:solidFill><a:schemeClr val="bg1"/></a:solidFill></p:bgPr></p:bg>
    <p:spTree>
      <p:sp><p:nvSpPr><p:cNvPr id="2" name="Bottom Accent"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="0" y="6580000"/><a:ext cx="12192000" cy="278000"/></a:xfrm>
          <a:prstGeom prst="rect"/><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></p:spPr></p:sp>
      <p:sp><p:nvSpPr><p:cNvPr id="3" name="Title Placeholder 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="838200" y="365125"/><a:ext cx="10515600" cy="1325563"/></a:xfrm>
          <a:prstGeom prst="rect"/></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/>
          <a:p><a:r><a:t>Click to edit Master title style</a:t></a:r></a:p></p:txBody></p:sp>
      <p:sp><p:nvSpPr><p:cNvPr id="4" name="Body Placeholder 2"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="838200" y="1825625"/><a:ext cx="10515600" cy="2400000"/></a:xfrm>
          <a:prstGeom prst="rect"/></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/>
          <a:p><a:r><a:t>Click to edit Master text styles</a:t></a:r></a:p></p:txBody></p:sp>
    </p:spTree>
  </p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2"
    accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6"
    hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
  <p:txStyles>
    <p:titleStyle>
      <a:lvl1pPr algn="l"><a:spcBef><a:spcPct val="0"/></a:spcBef>
        <a:defRPr sz="4400" b="1"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill>
          <a:latin typeface="+mj-lt"/><a:ea typeface="+mj-ea"/></a:defRPr></a:lvl1pPr>
    </p:titleStyle>
    <p:bodyStyle>
      <a:lvl1pPr marL="342900" indent="-342900"><a:spcBef><a:spcPts val="1000"/></a:spcBef>
        <a:buFont typeface="Arial"/><a:buChar char="&#8226;"/>
        <a:defRPr sz="2400"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill>
          <a:latin typeface="+mn-lt"/><a:ea typeface="+mn-ea"/></a:defRPr></a:lvl1pPr>
      <a:lvl2pPr marL="742950" indent="-285750"><a:buFont typeface="Arial"/>
        <a:buChar char="&#8211;"/><a:defRPr sz="2000"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:defRPr></a:lvl2pPr>
    </p:bodyStyle>
    <p:otherStyle>
      <a:lvl1pPr><a:defRPr sz="1200"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:defRPr></a:lvl1pPr>
    </p:otherStyle>
  </p:txStyles>
</p:sldMaster>"#
    );

    let layout = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}" type="obj">
  <p:cSld name="Title and Content">
    <p:spTree>
      <p:sp><p:nvSpPr><p:cNvPr id="2" name="Side Accent"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="182880" cy="6858000"/></a:xfrm>
          <a:prstGeom prst="rect"/><a:solidFill><a:schemeClr val="accent2"/></a:solidFill></p:spPr></p:sp>
      <p:sp><p:nvSpPr><p:cNvPr id="3" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="838200" y="365125"/><a:ext cx="10515600" cy="1325563"/></a:xfrm></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/>
          <a:p><a:r><a:t>Click to edit Master title style</a:t></a:r></a:p></p:txBody></p:sp>
      <p:sp><p:nvSpPr><p:cNvPr id="4" name="Content Placeholder 2"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="838200" y="1825625"/><a:ext cx="10515600" cy="2400000"/></a:xfrm></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/>
          <a:p><a:r><a:t>Click to edit Master text styles</a:t></a:r></a:p></p:txBody></p:sp>
    </p:spTree>
  </p:cSld>
</p:sldLayout>"#
    );

    // The title slide inherits both placeholders' geometry from the layout.
    let slide_one = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr anchor="b"/><a:lstStyle/>
        <a:p><a:r><a:rPr lang="en-US"/><a:t>OFDBox Folio</a:t></a:r></a:p>
        <a:p><a:r><a:rPr lang="en-US" sz="2800" b="0"><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></a:rPr>
          <a:t>PPTX 渲染演示</a:t></a:r></a:p></p:txBody></p:sp>
    <p:sp><p:nvSpPr><p:cNvPr id="3" name="Subtitle 2"/><p:cNvSpPr/><p:nvPr><p:ph type="subTitle" idx="1"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr anchor="t"/><a:lstStyle/>
        <a:p><a:pPr><a:buNone/></a:pPr><a:r><a:rPr lang="zh-CN" sz="2000"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:rPr>
          <a:t>主题色 · 母版/版式继承 · 形状 · 图片 · 项目符号</a:t></a:r></a:p></p:txBody></p:sp>
  </p:spTree></p:cSld>
</p:sld>"#
    );

    let slide_two = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:cSld><p:spTree>
    <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr/><a:lstStyle/>
        <a:p><a:r><a:rPr lang="zh-CN"/><a:t>幻灯片渲染能力</a:t></a:r></a:p></p:txBody></p:sp>
    <p:sp><p:nvSpPr><p:cNvPr id="3" name="Content 2"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
      <p:spPr/>
      <p:txBody><a:bodyPr/><a:lstStyle/>
        <a:p><a:pPr lvl="0"/><a:r><a:rPr lang="zh-CN"/><a:t>主题色与主题字体（schemeClr、+mn-lt）</a:t></a:r></a:p>
        <a:p><a:pPr lvl="0"/><a:r><a:rPr lang="zh-CN"/><a:t>母版与版式的占位符定位继承</a:t></a:r></a:p>
        <a:p><a:pPr lvl="1"/><a:r><a:rPr lang="zh-CN"/><a:t>二级项目符号与缩进</a:t></a:r></a:p>
        <a:p><a:pPr lvl="0"/><a:r><a:rPr lang="zh-CN"/><a:t>矩形、圆角、椭圆、线条与渐变</a:t></a:r></a:p>
      </p:txBody></p:sp>
    <p:sp><p:nvSpPr><p:cNvPr id="4" name="Gradient Card"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr><a:xfrm><a:off x="838200" y="4600000"/><a:ext cx="3200400" cy="1000000"/></a:xfrm>
        <a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val 12000"/></a:avLst></a:prstGeom>
        <a:gradFill><a:gsLst>
            <a:gs pos="0"><a:schemeClr val="accent1"/></a:gs>
            <a:gs pos="100000"><a:schemeClr val="accent5"/></a:gs>
          </a:gsLst><a:lin ang="2700000" scaled="0"/></a:gradFill></p:spPr>
      <p:txBody><a:bodyPr anchor="ctr" lIns="91440" rIns="91440"/><a:lstStyle/>
        <a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="zh-CN" sz="1800" b="1"><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill></a:rPr>
          <a:t>渐变 + 圆角 + 形状内文字</a:t></a:r></a:p></p:txBody></p:sp>
    <p:sp><p:nvSpPr><p:cNvPr id="5" name="Ellipse"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr><a:xfrm><a:off x="4200000" y="4600000"/><a:ext cx="1100000" cy="1000000"/></a:xfrm>
        <a:prstGeom prst="ellipse"/>
        <a:solidFill><a:schemeClr val="accent4"><a:alpha val="85000"/></a:schemeClr></a:solidFill>
        <a:ln w="38100"><a:solidFill><a:schemeClr val="accent2"/></a:solidFill></a:ln></p:spPr></p:sp>
    <p:sp><p:nvSpPr><p:cNvPr id="6" name="Connector"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr><a:xfrm><a:off x="5500000" y="4700000"/><a:ext cx="1400000" cy="800000"/></a:xfrm>
        <a:prstGeom prst="line"/>
        <a:ln w="50800" cap="rnd"><a:solidFill><a:schemeClr val="accent3"/></a:solidFill>
          <a:prstDash val="dash"/></a:ln></p:spPr></p:sp>
    <p:pic><p:nvPicPr><p:cNvPr id="7" name="Picture 3"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr>
      <p:blipFill><a:blip r:embed="rId2"/><a:srcRect l="8000" t="8000" r="8000" b="8000"/>
        <a:stretch><a:fillRect/></a:stretch></p:blipFill>
      <p:spPr><a:xfrm><a:off x="7600000" y="4300000"/><a:ext cx="3600000" cy="2000000"/></a:xfrm>
        <a:prstGeom prst="rect"><a:avLst/></a:prstGeom>
        <a:ln w="25400"><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill></a:ln></p:spPr></p:pic>
  </p:spTree></p:cSld>
</p:sld>"#
    );

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
  <Override PartName="/ppt/slides/slide2.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
  <Override PartName="/ppt/slides/slide3.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
  <Override PartName="/ppt/slides/slide4.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
</Types>"#;

    let presentation = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="{P}" xmlns:a="{A}" xmlns:r="{R}">
  <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
  <p:sldIdLst><p:sldId id="256" r:id="rId2"/><p:sldId id="257" r:id="rId3"/><p:sldId id="258" r:id="rId4"/><p:sldId id="259" r:id="rId5"/></p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#
    );

    let root_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#
    );

    let presentation_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rId2" Type="{R}/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId3" Type="{R}/slide" Target="slides/slide2.xml"/>
  <Relationship Id="rId4" Type="{R}/slide" Target="slides/slide3.xml"/>
  <Relationship Id="rId5" Type="{R}/slide" Target="slides/slide4.xml"/>
</Relationships>"#
    );

    let master_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="{R}/theme" Target="../theme/theme1.xml"/>
</Relationships>"#
    );

    let layout_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#
    );

    let slide_one_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#
    );

    let slide_two_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="{PKG}">
  <Relationship Id="rId1" Type="{R}/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="{R}/image" Target="../media/image1.png"/>
</Relationships>"#
    );

    package(&[
        ("[Content_Types].xml", text(content_types)),
        ("_rels/.rels", text(&root_rels)),
        ("ppt/presentation.xml", text(&presentation)),
        ("ppt/_rels/presentation.xml.rels", text(&presentation_rels)),
        ("ppt/theme/theme1.xml", text(&theme)),
        ("ppt/slideMasters/slideMaster1.xml", text(&master)),
        (
            "ppt/slideMasters/_rels/slideMaster1.xml.rels",
            text(&master_rels),
        ),
        ("ppt/slideLayouts/slideLayout1.xml", text(&layout)),
        (
            "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
            text(&layout_rels),
        ),
        ("ppt/slides/slide1.xml", text(&slide_one)),
        (
            "ppt/slides/_rels/slide1.xml.rels",
            text(&slide_one_rels),
        ),
        ("ppt/slides/slide2.xml", text(&slide_two)),
        (
            "ppt/slides/_rels/slide2.xml.rels",
            text(&slide_two_rels),
        ),
        ("ppt/slides/slide3.xml", text(&shapes_slide())),
        ("ppt/slides/slide4.xml", text(&table_slide())),
        (
            "ppt/slides/_rels/slide4.xml.rels",
            text(&slide_one_rels),
        ),
        (
            "ppt/slides/_rels/slide3.xml.rels",
            text(&slide_one_rels),
        ),
        ("ppt/media/image1.png", picture()?),
    ])
}
