//! Hand-written metafile records: each fixture is the smallest file that
//! exercises one reading rule.

use ofdbox_folio_ir::{
    Block, ComposedItem, FillRule, Geometry, Inline, Paint, Paragraph, Path, Point, ResourceStore,
    Rgba, Twips,
};

/// A 100 by 100 pixel reference device that measures one millimetre per pixel,
/// so logical coordinates, millimetres and the 100 mm frame agree.
fn emf(records: &[Vec<u8>]) -> Vec<u8> {
    let mut file = vec![0_u8; 88];
    let mut word =
        |offset: usize, bytes: &[u8]| file[offset..offset + bytes.len()].copy_from_slice(bytes);
    word(0, &1_u32.to_le_bytes());
    word(4, &88_u32.to_le_bytes());
    word(40, b" EMF");
    word(44, &0x0001_0000_u32.to_le_bytes());
    for (offset, value) in [
        (8, 0_i32),
        (12, 0),
        (16, 99),
        (20, 99),
        (24, 0),
        (28, 0),
        (32, 10_000),
        (36, 10_000),
        (72, 100),
        (76, 100),
        (80, 100),
        (84, 100),
    ] {
        word(offset, &value.to_le_bytes());
    }
    for record in records {
        file.extend_from_slice(record);
    }
    file
}

fn record(kind: u32, fields: &[i32]) -> Vec<u8> {
    let size = 8 + fields.len() * 4;
    let mut bytes = vec![0_u8; size];
    bytes[0..4].copy_from_slice(&kind.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    for (index, value) in fields.iter().enumerate() {
        bytes[8 + index * 4..12 + index * 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn eof() -> Vec<u8> {
    record(14, &[0, 0, 0])
}

/// A `STRETCHDIBITS` record carrying an 8 by 8 one-bit bitmap.
fn stretch_dibits(x: i32, y: i32) -> Vec<u8> {
    let mut dib = Vec::new();
    let mut header = vec![0_u8; 40];
    header[0..4].copy_from_slice(&40_u32.to_le_bytes());
    header[4..8].copy_from_slice(&8_i32.to_le_bytes());
    header[8..12].copy_from_slice(&8_i32.to_le_bytes());
    header[12..14].copy_from_slice(&1_u16.to_le_bytes());
    header[14..16].copy_from_slice(&1_u16.to_le_bytes());
    dib.extend_from_slice(&header);
    for (red, green, blue) in [(0_u8, 0_u8, 0_u8), (255, 255, 255)] {
        dib.extend_from_slice(&[blue, green, red, 0]);
    }
    dib.extend_from_slice(&[0xAA_u8; 32]);
    let fixed = 80_usize;
    let info = 48_usize;
    let bits = 32_usize;
    let size = 8 + (fixed - 8) + dib.len();
    let mut bytes = vec![0_u8; size];
    bytes[0..4].copy_from_slice(&81_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    let fields = [
        0_i32,
        0,
        0,
        0, // Bounds
        x,
        y,
        0,
        0, // xDest, yDest, xSrc, ySrc
        8,
        8, // cxSrc, cySrc
        fixed as i32,
        info as i32,
        (fixed + info) as i32,
        bits as i32,            // DIB fields
        0,                      // iUsageSrc
        0x00CC_0020_u32 as i32, // dwRop
        8,
        8, // cxDest, cyDest
    ];
    for (index, value) in fields.iter().enumerate() {
        bytes[8 + index * 4..12 + index * 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[fixed..].copy_from_slice(&dib);
    bytes
}

fn read(bytes: &[u8]) -> (ofdbox_folio_metafile::Picture, ResourceStore) {
    let mut store = ResourceStore::default();
    let picture = ofdbox_folio_metafile::read(bytes, &mut |image| store.add_image(image))
        .expect("the fixture is a metafile");
    (picture, store)
}

fn shape(item: &ComposedItem) -> &ofdbox_folio_ir::ComposedShape {
    match item {
        ComposedItem::Shape(shape) => shape,
        other => panic!("expected a shape, found {other:?}"),
    }
}

fn path(shape: &ofdbox_folio_ir::ComposedShape) -> &Path {
    match &shape.geometry {
        Geometry::Path(path) => path,
        other => panic!("expected a path, found {other:?}"),
    }
}

fn paragraph(text: &ofdbox_folio_ir::ComposedShape) -> &Paragraph {
    let flow = text.text.as_ref().expect("the shape carries text");
    match &flow.blocks[0] {
        Block::Paragraph(paragraph) => paragraph,
        other => panic!("expected a paragraph, found {other:?}"),
    }
}

#[test]
fn a_stretched_bitmap_becomes_an_image_at_its_destination() {
    let (picture, store) = read(&emf(&[stretch_dibits(10, 20), eof()]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Image(image) = &picture.items[0] else {
        panic!("expected an image");
    };
    assert_eq!(image.rect.width, 8.0);
    assert_eq!(image.rect.height, 8.0);
    assert_eq!((image.transform.e, image.transform.f), (10.0, 20.0));
    assert_eq!(image.transform.a, 1.0);
    assert_eq!(picture.width, 100.0);
    let asset = store.image(image.asset).expect("the bitmap is registered");
    assert_eq!((asset.pixel_width, asset.pixel_height), (8, 8));
}

#[test]
fn a_rectangle_uses_the_selected_brush_and_pen() {
    let pen = record(38, &[0, 0, 2, 0, 0x0000_00FF]);
    let brush = record(39, &[1, 0, 0x00FF_0000, 0]);
    let select_pen = record(37, &[0]);
    let select_brush = record(37, &[1]);
    let rectangle = record(43, &[10, 20, 30, 40]);
    let (picture, _) = read(&emf(&[
        pen,
        brush,
        select_pen,
        select_brush,
        rectangle,
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let shape = shape(&picture.items[0]);
    assert_eq!(shape.fill, Some(Paint::Color(Rgba::new(0, 0, 255, 255))));
    let stroke = shape.stroke.as_ref().expect("the pen draws");
    assert_eq!(stroke.style.width, 2.0);
    assert_eq!(stroke.paint, Paint::Color(Rgba::new(255, 0, 0, 255)));
    let bounds = path(shape).bounds().expect("a rectangle has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (10.0, 20.0, 20.0, 20.0)
    );
}

#[test]
fn legacy_select_clip_path_uses_the_current_path_bracket() {
    let point = |x: i32, y: i32| ((y & 0xFFFF) << 16) | (x & 0xFFFF);
    let path = [
        record(59, &[]),
        record(
            86,
            &[
                0,
                0,
                0,
                0,
                4,
                point(10, 10),
                point(30, 10),
                point(30, 30),
                point(10, 30),
            ],
        ),
        record(60, &[]),
    ];
    let mut records = path.to_vec();
    records.push(record(67, &[5]));
    records.push(record(43, &[0, 0, 50, 50]));
    records.push(eof());
    let (picture, _) = read(&emf(&records));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the selected path clip group");
    };
    let clip = group.clip.as_ref().expect("the path is the clip");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (10.0, 10.0, 20.0, 20.0)
    );

    let mut records = path.to_vec();
    records.push(record(67, &[4]));
    records.push(record(43, &[0, 0, 50, 50]));
    records.push(eof());
    let (picture, _) = read(&emf(&records));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the excluded path clip group");
    };
    let clip = group.clip.as_ref().expect("the path is excluded");
    assert_eq!(clip.rule, FillRule::EvenOdd);
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 100.0, 100.0)
    );
}

#[test]
fn legacy_ext_select_clip_region_copies_and_resets_the_clip() {
    let region = record(75, &[48, 5, 32, 1, 1, 16, 0, 0, 10, 10, 0, 0, 10, 10]);
    let rectangle = record(43, &[0, 0, 50, 50]);
    let (picture, _) = read(&emf(&[region.clone(), rectangle.clone(), eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Group(group) = picture.items.last().expect("clipped draw") else {
        panic!("expected the region clip group");
    };
    let clip = group.clip.as_ref().expect("the group carries a clip");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 10.0, 10.0)
    );

    let reset = record(75, &[0, 5]);
    let (picture, _) = read(&emf(&[region, reset, rectangle, eof()]));
    assert_eq!(picture.skipped, 0);
    assert!(matches!(picture.items.last(), Some(ComposedItem::Shape(_))));
}

#[test]
fn legacy_select_clip_path_or_without_an_existing_clip_is_a_noop() {
    let point = |x: i32, y: i32| ((y & 0xFFFF) << 16) | (x & 0xFFFF);
    let (picture, _) = read(&emf(&[
        record(59, &[]),
        record(
            86,
            &[
                0,
                0,
                0,
                0,
                4,
                point(10, 10),
                point(30, 10),
                point(30, 30),
                point(10, 30),
            ],
        ),
        record(60, &[]),
        record(67, &[2]),
        record(43, &[0, 0, 50, 50]),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    assert!(matches!(picture.items[0], ComposedItem::Shape(_)));
}

#[test]
fn legacy_clip_records_intersect_exclude_offset_and_restore() {
    let rectangle = record(43, &[10, 20, 30, 40]);
    let (picture, _) = read(&emf(&[
        record(30, &[0, 0, 20, 20]),
        rectangle.clone(),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the intersection clip group");
    };
    let clip = group.clip.as_ref().expect("the rectangle is clipped");
    assert_eq!(clip.rule, FillRule::NonZero);
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 20.0, 20.0)
    );

    let (picture, _) = read(&emf(&[
        record(29, &[0, 0, 20, 20]),
        rectangle.clone(),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the exclusion clip group");
    };
    let clip = group.clip.as_ref().expect("the rectangle is excluded");
    assert_eq!(clip.rule, FillRule::EvenOdd);
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 100.0, 100.0)
    );

    let (picture, _) = read(&emf(&[
        record(30, &[0, 0, 20, 20]),
        record(28, &[5, 0]),
        rectangle.clone(),
        eof(),
    ]));
    let group = picture
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            ComposedItem::Group(group) if group.clip.is_some() => Some(group),
            _ => None,
        })
        .expect("the offset clip group");
    let bounds = group
        .clip
        .as_ref()
        .and_then(|clip| clip.path.bounds())
        .expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (5.0, 0.0, 20.0, 20.0)
    );

    let (picture, _) = read(&emf(&[
        record(30, &[0, 0, 20, 20]),
        record(33, &[]),
        record(29, &[0, 0, 10, 10]),
        record(34, &[-1]),
        rectangle,
        eof(),
    ]));
    let group = picture
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            ComposedItem::Group(group) if group.clip.is_some() => Some(group),
            _ => None,
        })
        .expect("the restored clip group");
    let clip = group.clip.as_ref().expect("the restored clip");
    assert_eq!(clip.rule, FillRule::NonZero);
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 20.0, 20.0)
    );
}

#[test]
fn only_geometric_legacy_pen_widths_follow_the_transform_scale() {
    let mut records = vec![
        record(17, &[8]),
        record(9, &[100, 100]),
        record(11, &[200, 200]),
    ];
    let cosmetic = record(38, &[0, 0, 1, 0, 0x0000_00FF]);
    let rectangle = record(43, &[10, 20, 30, 40]);
    let mut input = records.clone();
    input.extend([cosmetic, record(37, &[0]), rectangle.clone(), eof()]);
    let (picture, _) = read(&emf(&input));
    let cosmetic_shape = shape(&picture.items[0]);
    let stroke = cosmetic_shape
        .stroke
        .as_ref()
        .expect("the cosmetic pen draws");
    assert_eq!(stroke.style.width, 1.0);
    assert_eq!(
        (cosmetic_shape.transform.a, cosmetic_shape.transform.d),
        (2.0, 2.0)
    );

    records.push(record(38, &[0, 0x1_0000, 1, 0, 0x0000_00FF]));
    records.extend([record(37, &[0]), rectangle, eof()]);
    let (picture, _) = read(&emf(&records));
    let geometric_shape = shape(&picture.items[0]);
    let stroke = geometric_shape
        .stroke
        .as_ref()
        .expect("the geometric pen draws");
    assert_eq!(stroke.style.width, 2.0);
    assert_eq!(
        (geometric_shape.transform.a, geometric_shape.transform.d),
        (2.0, 2.0)
    );
}

#[test]
fn the_world_transform_scales_and_moves_the_drawing() {
    // EMR_SETWORLDTRANSFORM: x' = 2x + 5, y' = 2y + 7.
    let mut transform = vec![0_u8; 32];
    transform[0..4].copy_from_slice(&35_u32.to_le_bytes());
    transform[4..8].copy_from_slice(&32_u32.to_le_bytes());
    for (index, value) in [2.0_f32, 0.0, 0.0, 2.0, 5.0, 7.0].into_iter().enumerate() {
        transform[8 + index * 4..12 + index * 4].copy_from_slice(&value.to_le_bytes());
    }
    let rectangle = record(43, &[10, 20, 30, 40]);
    let (picture, _) = read(&emf(&[transform, rectangle, eof()]));
    let shape = shape(&picture.items[0]);
    assert_eq!(shape.transform.a, 2.0);
    assert_eq!(shape.transform.d, 2.0);
    assert_eq!((shape.transform.e, shape.transform.f), (5.0, 7.0));
}

#[test]
fn the_window_and_viewport_extents_scale_the_drawing() {
    let map_mode = record(17, &[8]);
    let window_org = record(10, &[10, 10]);
    let window_ext = record(9, &[100, 100]);
    let viewport_ext = record(11, &[200, 100]);
    let rectangle = record(43, &[10, 20, 30, 40]);
    let (picture, _) = read(&emf(&[
        map_mode,
        window_org,
        window_ext,
        viewport_ext,
        rectangle,
        eof(),
    ]));
    let shape = shape(&picture.items[0]);
    // device = (logical - (10, 10)) * (2, 1)
    assert_eq!((shape.transform.a, shape.transform.d), (2.0, 1.0));
    assert_eq!((shape.transform.e, shape.transform.f), (-20.0, -10.0));
}

/// `EMR_EXTCREATEFONTINDIRECTW` selecting Calibri at 20 logical units.
fn font(face: &str) -> Vec<u8> {
    let mut bytes = vec![0_u8; 368];
    bytes[0..4].copy_from_slice(&82_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&368_u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&0_u32.to_le_bytes()); // ihFont
    bytes[12..16].copy_from_slice(&(-20_i32).to_le_bytes()); // lfHeight
    bytes[28..32].copy_from_slice(&400_u32.to_le_bytes()); // lfWeight
    for (index, unit) in face.encode_utf16().enumerate() {
        bytes[40 + index * 2..42 + index * 2].copy_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// `EMR_EXTTEXTOUTW` with an `EmrText` header and the UTF-16 string at its end.
fn text(reference: Point, content: &str) -> Vec<u8> {
    let units: Vec<u16> = content.encode_utf16().collect();
    let string_at = 80_usize;
    let size = string_at + units.len() * 2;
    let mut bytes = vec![0_u8; size];
    bytes[0..4].copy_from_slice(&84_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[24..28].copy_from_slice(&1_u32.to_le_bytes()); // iGraphicsMode
    bytes[28..32].copy_from_slice(&1.0_f32.to_le_bytes()); // exScale
    bytes[32..36].copy_from_slice(&1.0_f32.to_le_bytes()); // eyScale
    bytes[36..40].copy_from_slice(&(reference.x as i32).to_le_bytes());
    bytes[40..44].copy_from_slice(&(reference.y as i32).to_le_bytes());
    bytes[44..48].copy_from_slice(&(units.len() as u32).to_le_bytes());
    bytes[48..52].copy_from_slice(&(string_at as u32).to_le_bytes());
    for (index, unit) in units.iter().enumerate() {
        bytes[string_at + index * 2..string_at + 2 + index * 2]
            .copy_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[test]
fn a_text_record_keeps_its_face_size_colour_and_anchor() {
    let select = record(37, &[0]);
    let colour = record(24, &[0x00FF_0000_u32 as i32]); // blue
    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select,
        colour,
        text(Point::new(5.0, 15.0), "Hello"),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let item = &picture.items[0];
    // The reference point anchors the line, so the translation carries it.
    assert_eq!(
        (item_transform(item).e, item_transform(item).f),
        (5.0, 15.0)
    );
    let paragraph = paragraph(shape(item));
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "Hello");
    assert_eq!(run.style.family.name, "Calibri");
    assert_eq!(run.style.size, Twips::from_mm(20.0));
    assert_eq!(run.style.color, Rgba::new(0, 0, 255, 255));
    assert!(!run.style.bold);
}

/// `EMR_EXTTEXTOUTW` with per-character advance values in its Dx array.
fn text_advances(reference: Point, content: &str, advances: &[i32]) -> Vec<u8> {
    let units: Vec<u16> = content.encode_utf16().collect();
    let string_at = 80_usize;
    let dx_at = string_at + units.len() * 2;
    let size = dx_at + advances.len() * 4;
    let mut bytes = vec![0_u8; size];
    bytes[0..4].copy_from_slice(&84_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[24..28].copy_from_slice(&1_u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&1.0_f32.to_le_bytes());
    bytes[32..36].copy_from_slice(&1.0_f32.to_le_bytes());
    bytes[36..40].copy_from_slice(&(reference.x as i32).to_le_bytes());
    bytes[40..44].copy_from_slice(&(reference.y as i32).to_le_bytes());
    bytes[44..48].copy_from_slice(&(units.len() as u32).to_le_bytes());
    bytes[48..52].copy_from_slice(&(string_at as u32).to_le_bytes());
    bytes[72..76].copy_from_slice(&(dx_at as u32).to_le_bytes());
    for (index, unit) in units.iter().enumerate() {
        bytes[string_at + index * 2..string_at + 2 + index * 2]
            .copy_from_slice(&unit.to_le_bytes());
    }
    for (index, advance) in advances.iter().enumerate() {
        bytes[dx_at + index * 4..dx_at + index * 4 + 4].copy_from_slice(&advance.to_le_bytes());
    }
    bytes
}

#[test]
fn gdi_text_uses_its_character_advance_array() {
    let select = record(37, &[0]);
    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select,
        text_advances(Point::new(5.0, 15.0), "Hi", &[5, 6]),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 2);
    let first = &picture.items[0];
    let second = &picture.items[1];
    assert_eq!(
        (item_transform(first).e, item_transform(first).f),
        (5.0, 15.0)
    );
    assert_eq!(
        (item_transform(second).e, item_transform(second).f),
        (10.0, 15.0)
    );
    for (item, expected) in [(first, "H"), (second, "i")] {
        let paragraph = paragraph(shape(item));
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a text run");
        };
        assert_eq!(run.text, expected);
    }
}

#[test]
fn gdi_text_honours_opaque_and_clipped_options() {
    let select = record(37, &[0]);
    let mut label = text(Point::new(5.0, 15.0), "Hi");
    label[52..56].copy_from_slice(&0x6_u32.to_le_bytes());
    label[56..60].copy_from_slice(&0_i32.to_le_bytes());
    label[60..64].copy_from_slice(&0_i32.to_le_bytes());
    label[64..68].copy_from_slice(&40_i32.to_le_bytes());
    label[68..72].copy_from_slice(&20_i32.to_le_bytes());
    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select,
        record(25, &[0x0000_FF00_i32]),
        label,
        eof(),
    ]));
    assert_eq!(picture.items.len(), 2);
    let background = shape(&picture.items[0]);
    assert_eq!(
        background.fill,
        Some(Paint::Color(Rgba::new(0, 255, 0, 255)))
    );
    let ComposedItem::Group(group) = &picture.items[1] else {
        panic!("expected a text clip group");
    };
    let clip = group.clip.as_ref().expect("clipped text has a clip");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 40.0, 20.0)
    );
    assert_eq!(group.children.len(), 1);
    let paragraph = paragraph(shape(&group.children[0]));
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "Hi");
}

fn item_transform(item: &ComposedItem) -> &ofdbox_folio_ir::Matrix {
    match item {
        ComposedItem::Shape(shape) => &shape.transform,
        other => panic!("expected a shape, found {other:?}"),
    }
}

fn small_text(reference: Point, content: &str, options: u32) -> Vec<u8> {
    let bytes: Vec<u8> = if options & 0x200 != 0 {
        content.bytes().collect()
    } else {
        content
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect()
    };
    let text_at = if options & 0x100 == 0 { 52 } else { 36 };
    let size = text_at + bytes.len();
    let mut record = vec![0_u8; size];
    record[0..4].copy_from_slice(&108_u32.to_le_bytes());
    record[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    record[8..12].copy_from_slice(&(reference.x as i32).to_le_bytes());
    record[12..16].copy_from_slice(&(reference.y as i32).to_le_bytes());
    record[16..20].copy_from_slice(&(content.len() as u32).to_le_bytes());
    record[20..24].copy_from_slice(&options.to_le_bytes());
    record[24..28].copy_from_slice(&1_u32.to_le_bytes());
    record[28..32].copy_from_slice(&1.0_f32.to_le_bytes());
    record[32..36].copy_from_slice(&1.0_f32.to_le_bytes());
    record[text_at..].copy_from_slice(&bytes);
    record
}

#[test]
fn small_text_records_support_unicode_small_chars_and_missing_bounds() {
    let select = record(37, &[0]);
    let colour = record(24, &[0x00FF_0000_i32]);
    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select.clone(),
        colour.clone(),
        small_text(Point::new(5.0, 15.0), "Hi", 0),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let first_paragraph = paragraph(shape(&picture.items[0]));
    let Inline::Text(run) = &first_paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "Hi");
    assert_eq!(run.style.size, Twips::from_mm(20.0));

    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select,
        colour,
        small_text(Point::new(5.0, 15.0), "Hi", 0x300),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 1);
    let second_paragraph = paragraph(shape(&picture.items[0]));
    let Inline::Text(run) = &second_paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "Hi");
}

fn poly_text(first: (Point, &str), second: (Point, &str)) -> Vec<u8> {
    let first_units: Vec<u16> = first.1.encode_utf16().collect();
    let second_units: Vec<u16> = second.1.encode_utf16().collect();
    let first_at = 120_usize;
    let second_at = (first_at + first_units.len() * 2 + 3) & !3;
    let size = second_at + second_units.len() * 2;
    let mut record = vec![0_u8; size];
    record[0..4].copy_from_slice(&97_u32.to_le_bytes());
    record[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    record[24..28].copy_from_slice(&1_u32.to_le_bytes());
    record[28..32].copy_from_slice(&1.0_f32.to_le_bytes());
    record[32..36].copy_from_slice(&1.0_f32.to_le_bytes());
    record[36..40].copy_from_slice(&2_u32.to_le_bytes());
    for (index, (reference, units, string_at)) in [
        (first.0, &first_units, first_at),
        (second.0, &second_units, second_at),
    ]
    .into_iter()
    .enumerate()
    {
        let base = 40 + index * 40;
        record[base..base + 4].copy_from_slice(&(reference.x as i32).to_le_bytes());
        record[base + 4..base + 8].copy_from_slice(&(reference.y as i32).to_le_bytes());
        record[base + 8..base + 12].copy_from_slice(&(units.len() as u32).to_le_bytes());
        record[base + 12..base + 16].copy_from_slice(&(string_at as u32).to_le_bytes());
        for (offset, unit) in units.iter().enumerate() {
            record[string_at + offset * 2..string_at + offset * 2 + 2]
                .copy_from_slice(&unit.to_le_bytes());
        }
    }
    record
}

#[test]
fn poly_text_records_emit_each_emr_text() {
    let select = record(37, &[0]);
    let colour = record(24, &[0x00FF_0000_i32]);
    let (picture, _) = read(&emf(&[
        font("Calibri"),
        select,
        colour,
        poly_text(
            (Point::new(5.0, 15.0), "One"),
            (Point::new(5.0, 30.0), "Two"),
        ),
        eof(),
    ]));
    assert_eq!(picture.items.len(), 2);
    let mut texts = Vec::new();
    for item in &picture.items {
        let paragraph = paragraph(shape(item));
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a text run");
        };
        texts.push(run.text.clone());
    }
    assert_eq!(texts, ["One", "Two"]);
    assert_eq!(
        (
            item_transform(&picture.items[0]).e,
            item_transform(&picture.items[0]).f
        ),
        (5.0, 15.0)
    );
    assert_eq!(
        (
            item_transform(&picture.items[1]).e,
            item_transform(&picture.items[1]).f
        ),
        (5.0, 30.0)
    );
}

#[test]
fn bytes_that_are_neither_emf_nor_wmf_are_rejected() {
    assert!(!ofdbox_folio_metafile::is_metafile(b"not a metafile"));
    let mut store = ResourceStore::default();
    let error = ofdbox_folio_metafile::read(b"not a metafile", &mut |image| store.add_image(image))
        .expect_err("plain text is not a metafile");
    assert_eq!(error, ofdbox_folio_metafile::Error::Format);
}

#[test]
fn a_metafile_with_no_drawing_records_has_no_items() {
    let (picture, store) = read(&emf(&[record(18, &[2]), eof()]));
    assert!(picture.items.is_empty());
    assert_eq!(picture.skipped, 0);
    assert_eq!(store.images().count(), 0);
}

#[test]
fn a_record_for_a_shape_the_reader_does_not_draw_is_counted() {
    // EMR_PIE (47) is a drawing record this reader does not reproduce yet.
    let (picture, _) = read(&emf(&[
        record(47, &[0, 0, 10, 10, 0, 1_589_760, 3_153_000]),
        eof(),
    ]));
    assert!(picture.items.is_empty());
    assert_eq!(picture.skipped, 1);
}

/// A placeable Windows Metafile whose frame is 200 by 100 units at 1000 to the
/// inch, so each unit is 0.0254 millimetres.
#[test]
fn emf_geometric_extcreatepen_width_follows_the_world_scale() {
    let geometric = record(95, &[1, 0, 0, 0, 0, 0x1_0000, 10, 0, 0x00FF_0000]);
    let cosmetic = record(95, &[2, 0, 0, 0, 0, 0, 10, 0, 0x00FF_0000]);
    let scale = 2.0_f32.to_bits() as i32;
    let stream = emf(&[
        record(35, &[scale, 0, 0, scale, 0, 0]),
        geometric,
        record(37, &[1]),
        record(43, &[0, 0, 100, 100]),
        cosmetic,
        record(37, &[2]),
        record(43, &[0, 0, 100, 100]),
        eof(),
    ]);
    let (picture, _) = read(&stream);
    assert_eq!(picture.items.len(), 2);
    let geometric = shape(&picture.items[0]);
    let cosmetic = shape(&picture.items[1]);
    assert_eq!(
        geometric
            .stroke
            .as_ref()
            .expect("geometric stroke")
            .style
            .width,
        20.0
    );
    assert_eq!(
        cosmetic
            .stroke
            .as_ref()
            .expect("cosmetic stroke")
            .style
            .width,
        10.0
    );
}

fn wmf(records: &[Vec<u8>]) -> Vec<u8> {
    let mut file = vec![0_u8; 40];
    file[0..4].copy_from_slice(&[0xD7, 0xCD, 0xC6, 0x9A]);
    file[6..8].copy_from_slice(&0_i16.to_le_bytes());
    file[8..10].copy_from_slice(&0_i16.to_le_bytes());
    file[10..12].copy_from_slice(&200_i16.to_le_bytes());
    file[12..14].copy_from_slice(&100_i16.to_le_bytes());
    file[14..16].copy_from_slice(&1000_u16.to_le_bytes());
    file[22..24].copy_from_slice(&1_u16.to_le_bytes());
    file[24..26].copy_from_slice(&9_u16.to_le_bytes());
    file[26..28].copy_from_slice(&0x0300_u16.to_le_bytes());
    for record in records {
        file.extend_from_slice(record);
    }
    file
}

fn wmf_record(function: u16, params: &[u8]) -> Vec<u8> {
    let words = 3 + params.len().div_ceil(2);
    let mut bytes = Vec::with_capacity(words * 2);
    bytes.extend_from_slice(&(words as u32).to_le_bytes());
    bytes.extend_from_slice(&function.to_le_bytes());
    bytes.extend_from_slice(params);
    if params.len() % 2 == 1 {
        bytes.push(0);
    }
    bytes
}

fn wmf_words(function: u16, words: &[i16]) -> Vec<u8> {
    let mut params = Vec::new();
    for word in words {
        params.extend_from_slice(&word.to_le_bytes());
    }
    wmf_record(function, &params)
}

#[test]
fn a_wmf_polygon_uses_its_brush_and_the_placeable_frame() {
    let (picture, _) = read(&wmf(&[
        wmf_words(0x0103, &[8]),                         // SetMapMode(MM_ANISOTROPIC)
        wmf_words(0x020B, &[0, 0]),                      // SetWindowOrg: Y, X
        wmf_words(0x020C, &[100, 200]),                  // SetWindowExt: Y, X
        wmf_words(0x02FC, &[0, 0, 255, 0]),              // CreateBrushIndirect: blue
        wmf_words(0x012D, &[0]),                         // SelectObject(brush)
        wmf_words(0x02FA, &[5, 0, 0, 0, 0]),             // CreatePenIndirect: null pen
        wmf_words(0x012D, &[1]),                         // SelectObject(pen)
        wmf_words(0x0324, &[3, 0, 0, 200, 0, 100, 100]), // Polygon
        wmf_words(0x0000, &[]),
    ]));
    assert_eq!((picture.width, picture.height), (5.08, 2.54));
    assert_eq!(picture.skipped, 0);
    assert_eq!(picture.items.len(), 1);
    let shape = shape(&picture.items[0]);
    assert_eq!(shape.fill, Some(Paint::Color(Rgba::new(0, 0, 255, 255))));
    assert!(shape.stroke.is_none());
    assert_eq!((shape.transform.a, shape.transform.d), (0.0254, 0.0254));
    let bounds = path(shape).bounds().expect("the polygon has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 200.0, 100.0)
    );
}

#[test]
fn a_wmf_map_mode_is_supported_without_skipping() {
    for mode in [1_u16, 2, 3, 4, 5, 6, 7, 8] {
        let (picture, _) = read(&wmf(&[
            wmf_words(0x0103, &[mode as i16]),
            wmf_words(0x0000, &[]),
        ]));
        assert!(picture.items.is_empty(), "mode {mode}");
        assert_eq!(picture.skipped, 0, "mode {mode}");
    }
}

#[test]
fn wmf_text_records_are_drawn() {
    let (picture, _) = read(&wmf(&[
        wmf_words(0x0521, &[2, 0x6948, 10, 20]),
        wmf_words(0x0A32, &[10, 20, 2, 0, 0x6948]),
        wmf_words(0x0000, &[]),
    ]));
    assert_eq!(picture.items.len(), 2);
    let paragraph = paragraph(shape(&picture.items[0]));
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a WMF text run");
    };
    assert_eq!(run.text, "Hi");
}

#[test]
fn wmf_exttextout_glyph_indices_use_a_font_source() {
    struct MapGlyphs;
    impl ofdbox_folio_metafile::GlyphTextSource for MapGlyphs {
        fn glyph_text(
            &mut self,
            _face: &str,
            _bold: bool,
            _italic: bool,
            glyph: u16,
        ) -> Option<String> {
            match glyph {
                42 => Some("A".to_owned()),
                43 => Some("B".to_owned()),
                _ => None,
            }
        }
    }
    let bytes = wmf(&[
        wmf_words(0x0A32, &[10, 20, 4, 0x10, 42, 43]),
        wmf_words(0x0000, &[]),
    ]);
    let mut store = ResourceStore::default();
    let mut mapper = MapGlyphs;
    let picture = ofdbox_folio_metafile::read_with_glyphs(
        &bytes,
        &mut |image| store.add_image(image),
        &mut mapper,
    )
    .expect("the fixture is a metafile");
    assert_eq!(picture.diagnostics.glyph_index_text, 0);
    let paragraph = paragraph(shape(&picture.items[0]));
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a WMF text run");
    };
    assert_eq!(run.text, "AB");
}

#[test]
fn wmf_arc_pie_and_chord_records_emit_paths() {
    for function in [0x0817_u16, 0x081A, 0x0830] {
        let (picture, _) = read(&wmf(&[
            wmf_words(function, &[0, 0, 100, 100, 100, 100, 0, 0]),
            wmf_words(0x0000, &[]),
        ]));
        assert_eq!(picture.items.len(), 1, "function {function:#x}");
        assert!(!path(shape(&picture.items[0])).is_empty());
    }
}

#[test]
fn a_wmf_metric_map_mode_uses_physical_units_and_y_up() {
    let (picture, _) = read(&wmf(&[
        wmf_words(0x0103, &[2]),                        // SetMapMode(MM_LOMETRIC)
        wmf_words(0x02FC, &[0, 0, 255, 0]),             // CreateBrushIndirect: blue
        wmf_words(0x012D, &[0]),                        // SelectObject(brush)
        wmf_words(0x02FA, &[5, 0, 0, 0, 0]),            // CreatePenIndirect: null pen
        wmf_words(0x012D, &[1]),                        // SelectObject(pen)
        wmf_words(0x0324, &[3, 0, 0, 100, 0, 0, -100]), // Polygon
        wmf_words(0x0000, &[]),
    ]));
    assert_eq!(picture.skipped, 0);
    let shape = shape(&picture.items[0]);
    assert_eq!((shape.transform.a, shape.transform.d), (0.1, -0.1));
    let bounds = path(shape).bounds().expect("the polygon has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, -100.0, 100.0, 100.0)
    );
}

#[test]
fn a_wmf_viewport_extent_and_origin_drive_the_mapping() {
    let (picture, _) = read(&wmf(&[
        wmf_words(0x0103, &[8]),                       // SetMapMode(MM_ANISOTROPIC)
        wmf_words(0x020C, &[100, 100]),                // SetWindowExt: Y, X
        wmf_words(0x020E, &[50, 100]),                 // SetViewportExt: Y, X
        wmf_words(0x020D, &[10, 20]),                  // SetViewportOrg: Y, X
        wmf_words(0x020F, &[0, 0]),                    // OffsetWindowOrg: Y, X
        wmf_words(0x02FC, &[0, 0, 255, 0]),            // CreateBrushIndirect: blue
        wmf_words(0x012D, &[0]),                       // SelectObject(brush)
        wmf_words(0x02FA, &[5, 0, 0, 0, 0]),           // CreatePenIndirect: null pen
        wmf_words(0x012D, &[1]),                       // SelectObject(pen)
        wmf_words(0x0324, &[3, 0, 0, 100, 0, 0, 100]), // Polygon
        wmf_words(0x0000, &[]),
    ]));
    assert_eq!(picture.skipped, 0);
    let shape = shape(&picture.items[0]);
    assert_eq!(
        (
            shape.transform.a,
            shape.transform.d,
            shape.transform.e,
            shape.transform.f
        ),
        (0.0254, 0.0127, 0.508, 0.254)
    );
}

#[test]
fn a_wmf_stretched_bitmap_is_drawn_at_its_destination() {
    // DIB: 8 by 8, 24 bits per pixel, bottom-up rows of 24 bytes.
    let mut dib = vec![0_u8; 40 + 8 * 24];
    dib[0..4].copy_from_slice(&40_u32.to_le_bytes());
    dib[4..8].copy_from_slice(&8_i32.to_le_bytes());
    dib[8..12].copy_from_slice(&8_i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1_u16.to_le_bytes());
    dib[14..16].copy_from_slice(&24_u16.to_le_bytes());
    let mut params = Vec::new();
    params.extend_from_slice(&0x00CC_0020_u32.to_le_bytes()); // ROP
    for value in [0_u16, 8, 8, 0, 0, 8, 8, 0, 0] {
        // ColorUsage, SrcHeight, SrcWidth, YSrc, XSrc, DestHeight, DestWidth, YDst, XDst
        params.extend_from_slice(&value.to_le_bytes());
    }
    params.extend_from_slice(&dib);
    let (picture, store) = read(&wmf(&[wmf_record(0x0F43, &params), wmf_words(0x0000, &[])]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Image(image) = &picture.items[0] else {
        panic!("expected an image");
    };
    assert_eq!((image.rect.width, image.rect.height), (8.0, 8.0));
    assert_eq!((image.transform.a, image.transform.d), (0.0254, 0.0254));
    assert_eq!(
        store
            .image(image.asset)
            .map(|asset| (asset.pixel_width, asset.pixel_height)),
        Some((8, 8))
    );
}

fn plus_record(kind: u16, flags: u16, data: &[u8]) -> Vec<u8> {
    let size = 12 + data.len();
    let mut bytes = vec![0_u8; size];
    bytes[0..2].copy_from_slice(&kind.to_le_bytes());
    bytes[2..4].copy_from_slice(&flags.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
    bytes[12..].copy_from_slice(data);
    bytes
}

fn plus_comment(records: &[Vec<u8>]) -> Vec<u8> {
    let stream: Vec<u8> = records.iter().flatten().copied().collect();
    let size = 16 + stream.len();
    let mut bytes = vec![0_u8; size];
    bytes[0..4].copy_from_slice(&70_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[8..12].copy_from_slice(&((4 + stream.len()) as u32).to_le_bytes());
    bytes[12..16].copy_from_slice(b"EMF+");
    bytes[16..].copy_from_slice(&stream);
    bytes
}

#[test]
fn emf_plus_texture_brush_tiles_a_bitmap() {
    let mut image = vec![0x02, 0x10, 0xC0, 0xDB];
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0_u8; 16]);
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    image.extend_from_slice(&13_u32.to_be_bytes());
    image.extend_from_slice(b"IHDR");
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut object = vec![0x02, 0x10, 0xC0, 0xDB];
    object.extend_from_slice(&2_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    object.extend_from_slice(&image);
    let mut rects = Vec::new();
    rects.extend_from_slice(&1_u32.to_le_bytes());
    rects.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 5.0, 5.0] {
        rects.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0101, &object),
        plus_record(0x400A, 0x0000, &rects),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(clip) = &picture.items[0] else {
        panic!("expected the texture clip group");
    };
    let bounds = clip
        .clip
        .as_ref()
        .and_then(|clip| clip.path.bounds())
        .expect("texture clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (-0.5, -0.5, 5.0, 5.0)
    );
    assert_eq!(clip.children.len(), 9);
    let mut asset = None;
    for item in &clip.children {
        let ComposedItem::Image(image) = item else {
            panic!("expected a texture tile");
        };
        assert_eq!((image.rect.width, image.rect.height), (2.0, 2.0));
        asset = Some(asset.unwrap_or(image.asset));
        assert_eq!(Some(image.asset), asset);
    }
    let ComposedItem::Image(first) = &clip.children[0] else {
        panic!("expected a texture tile");
    };
    assert_eq!(
        (first.transform.a, first.transform.e, first.transform.f),
        (1.0, -0.5, -0.5)
    );
    let ComposedItem::Image(second) = &clip.children[1] else {
        panic!("expected a texture tile");
    };
    assert_eq!(
        (second.transform.a, second.transform.e, second.transform.f),
        (1.0, 1.5, -0.5)
    );
}

#[test]
fn emf_plus_texture_brush_applies_transform_and_clamp() {
    let mut image = vec![0x02, 0x10, 0xC0, 0xDB];
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0_u8; 16]);
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    image.extend_from_slice(&13_u32.to_be_bytes());
    image.extend_from_slice(b"IHDR");
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let make_stream = |flags: u32| {
        let mut object = vec![0x02, 0x10, 0xC0, 0xDB];
        object.extend_from_slice(&2_u32.to_le_bytes());
        object.extend_from_slice(&flags.to_le_bytes());
        object.extend_from_slice(&4_u32.to_le_bytes());
        for value in [2.0_f32, 0.0, 0.0, 2.0, 0.0, 0.0] {
            object.extend_from_slice(&value.to_le_bytes());
        }
        object.extend_from_slice(&image);
        let mut rects = Vec::new();
        rects.extend_from_slice(&1_u32.to_le_bytes());
        rects.extend_from_slice(&1_u32.to_le_bytes());
        for value in [0.0_f32, 0.0, 5.0, 5.0] {
            rects.extend_from_slice(&value.to_le_bytes());
        }
        plus_comment(&[
            plus_record(
                0x4001,
                1,
                &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
            ),
            plus_record(0x4008, 0x0101, &object),
            plus_record(0x400A, 0x0000, &rects),
        ])
    };

    let stream = make_stream(0x2);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let ComposedItem::Group(clip) = &picture.items[0] else {
        panic!("expected the texture clip group");
    };
    assert_eq!(clip.children.len(), 1);
    let ComposedItem::Image(tile) = &clip.children[0] else {
        panic!("expected one clamped tile");
    };
    assert_eq!((tile.transform.a, tile.transform.d), (2.0, 2.0));

    let stream = make_stream(0x102);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let ComposedItem::Group(clip) = &picture.items[0] else {
        panic!("expected the texture clip group");
    };
    let ComposedItem::Image(tile) = &clip.children[0] else {
        panic!("expected one clamped tile");
    };
    assert_eq!((tile.transform.a, tile.transform.d), (1.0, 1.0));
    assert_eq!(clip.children.len(), 1);
}

#[test]
fn emf_plus_texture_brush_falls_back_when_the_stream_uses_get_dc() {
    let mut image = vec![0x02, 0x10, 0xC0, 0xDB];
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0_u8; 16]);
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    image.extend_from_slice(&13_u32.to_be_bytes());
    image.extend_from_slice(b"IHDR");
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&2_u32.to_be_bytes());
    image.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut object = vec![0x02, 0x10, 0xC0, 0xDB];
    object.extend_from_slice(&2_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    object.extend_from_slice(&image);
    let mut rects = Vec::new();
    rects.extend_from_slice(&1_u32.to_le_bytes());
    rects.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 5.0, 5.0] {
        rects.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4004, 0, &[]),
        plus_record(0x4008, 0x0101, &object),
        plus_record(0x400A, 0x0000, &rects),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(picture.diagnostics.emf_plus_fallback);
}

#[test]
fn emf_plus_hatch_brush_fills_its_rectangles() {
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    object.extend_from_slice(&0xFF11_2233_u32.to_le_bytes());
    object.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    let mut rects = Vec::new();
    rects.extend_from_slice(&1_u32.to_le_bytes());
    rects.extend_from_slice(&1_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 30.0, 40.0] {
        rects.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0101, &object),
        plus_record(0x400A, 0x0000, &rects),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 2);
    let background = shape(&picture.items[0]);
    assert_eq!(
        background.fill,
        Some(Paint::Color(Rgba::new(255, 255, 255, 255)))
    );
    let bounds = path(background).bounds().expect("the rectangle has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (10.0, 20.0, 30.0, 40.0)
    );
    assert_eq!(
        (background.transform.e, background.transform.f),
        (-0.5, -0.5)
    );
    let ComposedItem::Group(pattern) = &picture.items[1] else {
        panic!("expected the hatch lines in a clipped group");
    };
    assert!(pattern.clip.is_some());
    let lines = shape(&pattern.children[0]);
    assert!(lines.fill.is_none());
    let stroke = lines.stroke.as_ref().expect("hatch stroke");
    assert_eq!(stroke.paint, Paint::Color(Rgba::new(0x11, 0x22, 0x33, 255)));
    assert!(!path(lines).is_empty());
}

#[test]
fn emf_plus_hatch_brushes_draw_diagonal_zigzag_and_wave_patterns() {
    for style in [18_u32, 19, 36, 37] {
        let mut object = Vec::new();
        object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
        object.extend_from_slice(&1_u32.to_le_bytes());
        object.extend_from_slice(&style.to_le_bytes());
        object.extend_from_slice(&0xFF00_8000_u32.to_le_bytes());
        object.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        let mut rects = Vec::new();
        rects.extend_from_slice(&1_u32.to_le_bytes());
        rects.extend_from_slice(&1_u32.to_le_bytes());
        for value in [10.0_f32, 20.0, 30.0, 40.0] {
            rects.extend_from_slice(&value.to_le_bytes());
        }
        let stream = plus_comment(&[
            plus_record(
                0x4001,
                1,
                &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
            ),
            plus_record(0x4008, 0x0101, &object),
            plus_record(0x400A, 0x0000, &rects),
        ]);
        let (picture, _) = read(&emf(&[stream, eof()]));
        assert_eq!(picture.items.len(), 2, "style {style}");
        let ComposedItem::Group(pattern) = &picture.items[1] else {
            panic!("style {style}: expected a pattern group");
        };
        assert!(pattern.clip.is_some(), "style {style} is clipped");
        let lines = shape(&pattern.children[0]);
        assert!(
            lines.fill.is_some() || lines.stroke.is_some(),
            "style {style} draws its pattern"
        );
        assert!(!path(lines).is_empty(), "style {style} draws lines");
    }
}

#[test]
fn emf_plus_all_hatch_styles_draw_pattern_lines() {
    for style in 0..=52_u32 {
        let mut object = Vec::new();
        object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
        object.extend_from_slice(&1_u32.to_le_bytes());
        object.extend_from_slice(&style.to_le_bytes());
        object.extend_from_slice(&0xFF00_8000_u32.to_le_bytes());
        object.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        let mut rects = Vec::new();
        rects.extend_from_slice(&1_u32.to_le_bytes());
        rects.extend_from_slice(&1_u32.to_le_bytes());
        for value in [10.0_f32, 20.0, 30.0, 40.0] {
            rects.extend_from_slice(&value.to_le_bytes());
        }
        let stream = plus_comment(&[
            plus_record(
                0x4001,
                1,
                &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
            ),
            plus_record(0x4008, 0x0101, &object),
            plus_record(0x400A, 0x0000, &rects),
        ]);
        let (picture, _) = read(&emf(&[stream, eof()]));
        assert_eq!(picture.items.len(), 2, "style {style}");
        let ComposedItem::Group(pattern) = &picture.items[1] else {
            panic!("style {style}: expected a pattern group");
        };
        assert!(pattern.clip.is_some(), "style {style} is clipped");
        let lines = shape(&pattern.children[0]);
        assert!(
            lines.fill.is_some() || lines.stroke.is_some(),
            "style {style} draws its pattern"
        );
        assert!(!path(lines).is_empty(), "style {style} draws lines");
    }
}

#[test]
fn emf_plus_pie_and_arc_records_draw_their_wedges() {
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    for value in [0.0_f32, 90.0, 10.0, 20.0, 40.0, 30.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[header.clone(), plus_record(0x4010, 0x8000, &fill)]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let filled = shape(&picture.items[0]);
    assert_eq!(filled.fill, Some(Paint::Color(Rgba::new(255, 0, 0, 255))));
    let bounds = path(filled).bounds().expect("the pie has bounds");
    assert!(bounds.x >= 10.0 && bounds.y >= 20.0);
    assert!(bounds.x + bounds.width <= 50.001 && bounds.y + bounds.height <= 50.001);

    let mut pen = Vec::new();
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&2_u32.to_le_bytes());
    pen.extend_from_slice(&1.0_f32.to_le_bytes());
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    let mut shape_data = Vec::new();
    for value in [0.0_f32, 90.0, 10.0, 20.0, 40.0, 30.0] {
        shape_data.extend_from_slice(&value.to_le_bytes());
    }
    for (label, kind) in [("draw-pie", 0x4011_u16), ("draw-arc", 0x4012_u16)] {
        let stream = plus_comment(&[
            header.clone(),
            plus_record(0x4008, 0x0201, &pen),
            plus_record(kind, 0x0001, &shape_data),
        ]);
        let (picture, _) = read(&emf(&[stream, eof()]));
        assert_eq!(picture.items.len(), 1, "{label}");
        let outlined = shape(&picture.items[0]);
        assert!(outlined.fill.is_none(), "{label}");
        assert!(outlined.stroke.is_some(), "{label}");
        let bounds = path(outlined).bounds().expect("the shape has bounds");
        assert!(
            bounds.width > 0.0 && bounds.height > 0.0,
            "{label}: {bounds:?}"
        );
    }
}

#[test]
fn emf_plus_fill_region_uses_its_rectangular_region_object() {
    let mut region = Vec::new();
    region.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    region.extend_from_slice(&0_u32.to_le_bytes());
    region.extend_from_slice(&0x1000_0000_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 30.0, 40.0] {
        region.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0401, &region),
        plus_record(0x4013, 0x8001, &0xFF00_FF00_u32.to_le_bytes()),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let filled = shape(&picture.items[0]);
    assert_eq!(filled.fill, Some(Paint::Color(Rgba::new(0, 255, 0, 255))));
    let bounds = path(filled).bounds().expect("the region has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (10.0, 20.0, 30.0, 40.0)
    );
}

#[test]
fn emf_plus_region_trees_combine_rectangles_with_boolean_operations() {
    fn rect_node(x: f32, y: f32, width: f32, height: f32, out: &mut Vec<u8>) {
        out.extend_from_slice(&0x1000_0000_u32.to_le_bytes());
        for value in [x, y, width, height] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    let mut union = Vec::new();
    union.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    union.extend_from_slice(&2_u32.to_le_bytes());
    union.extend_from_slice(&2_u32.to_le_bytes());
    rect_node(10.0, 20.0, 30.0, 40.0, &mut union);
    rect_node(50.0, 20.0, 10.0, 10.0, &mut union);
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let stream = plus_comment(&[
        header.clone(),
        plus_record(0x4008, 0x0401, &union),
        plus_record(0x4013, 0x8001, &0xFF00_FF00_u32.to_le_bytes()),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 2);
    for item in &picture.items {
        let mut current = item;
        while let ComposedItem::Group(group) = current {
            assert_eq!(group.children.len(), 1);
            current = &group.children[0];
        }
        assert_eq!(
            shape(current).fill,
            Some(Paint::Color(Rgba::new(0, 255, 0, 255)))
        );
    }

    let mut exclude = Vec::new();
    exclude.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    exclude.extend_from_slice(&2_u32.to_le_bytes());
    exclude.extend_from_slice(&4_u32.to_le_bytes());
    rect_node(10.0, 20.0, 30.0, 40.0, &mut exclude);
    rect_node(20.0, 30.0, 10.0, 10.0, &mut exclude);
    let stream = plus_comment(&[
        header,
        plus_record(0x4008, 0x0401, &exclude),
        plus_record(0x4013, 0x8001, &0xFF00_FF00_u32.to_le_bytes()),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the excluded region to use a clip group");
    };
    assert!(group.clip.is_some());
    assert_eq!(group.children.len(), 1);
}

#[test]
fn emf_plus_set_clip_region_uses_boolean_region_trees() {
    fn rect_node(x: f32, y: f32, width: f32, height: f32, out: &mut Vec<u8>) {
        out.extend_from_slice(&0x1000_0000_u32.to_le_bytes());
        for value in [x, y, width, height] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    let mut union = Vec::new();
    union.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    union.extend_from_slice(&2_u32.to_le_bytes());
    union.extend_from_slice(&2_u32.to_le_bytes());
    rect_node(10.0, 20.0, 30.0, 40.0, &mut union);
    rect_node(50.0, 20.0, 10.0, 10.0, &mut union);
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 100.0, 100.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0401, &union),
        plus_record(0x4034, 0x0001, &[]),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(!picture.diagnostics.emf_plus_fallback);
    assert_eq!(picture.items.len(), 2);
    for item in &picture.items {
        let ComposedItem::Group(group) = item else {
            panic!("expected a boolean region clip group");
        };
        assert!(group.clip.is_some());
        let mut current = item;
        while let ComposedItem::Group(group) = current {
            assert_eq!(group.children.len(), 1);
            current = &group.children[0];
        }
        assert_eq!(
            shape(current).fill,
            Some(Paint::Color(Rgba::new(255, 0, 0, 255)))
        );
    }
}

#[test]
fn emf_plus_relative_point_arrays_are_decoded() {
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut polygon = Vec::new();
    polygon.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    polygon.extend_from_slice(&3_u32.to_le_bytes());
    polygon.extend_from_slice(&[0x0A, 0x14, 0x7F, 0x7E, 0x05, 0x05]);
    let stream = plus_comment(&[header.clone(), plus_record(0x400C, 0x8800, &polygon)]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let polygon_shape = shape(&picture.items[0]);
    let bounds = path(polygon_shape)
        .bounds()
        .expect("the polygon has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (9.0, 18.0, 5.0, 5.0)
    );

    let mut extremes = Vec::new();
    extremes.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    extremes.extend_from_slice(&3_u32.to_le_bytes());
    extremes.extend_from_slice(&[0x3F, 0x3F, 0x40, 0x40, 0xBF, 0xFF, 0xC0, 0x00]);
    let stream = plus_comment(&[header.clone(), plus_record(0x400C, 0x8800, &extremes)]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let extreme_shape = shape(&picture.items[0]);
    let bounds = path(extreme_shape)
        .bounds()
        .expect("the polygon has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (-1.0, -16385.0, 16383.0, 16448.0)
    );

    let mut closed = Vec::new();
    closed.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    closed.extend_from_slice(&0.0_f32.to_le_bytes());
    closed.extend_from_slice(&4_u32.to_le_bytes());
    closed.extend_from_slice(&[0x0A, 0x0A, 0x0A, 0x00, 0x00, 0x0A, 0x00, 0x76]);
    let stream = plus_comment(&[header, plus_record(0x4016, 0x8800, &closed)]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let closed_shape = shape(&picture.items[0]);
    assert_eq!(
        closed_shape.fill,
        Some(Paint::Color(Rgba::new(255, 0, 0, 255)))
    );
    let bounds = path(closed_shape)
        .bounds()
        .expect("the closed curve has bounds");
    assert!(bounds.x >= 10.0 && bounds.y >= 10.0);
    assert!(bounds.x + bounds.width <= 20.001 && bounds.y + bounds.height <= 20.001);
}

#[test]
fn emf_plus_curve_and_bezier_records_render_paths() {
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut pen = Vec::new();
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&2_u32.to_le_bytes());
    pen.extend_from_slice(&1.0_f32.to_le_bytes());
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    let points = [10.0_f32, 10.0, 20.0, 30.0, 40.0, 10.0, 0.0, 40.0];
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFF00_8000_u32.to_le_bytes());
    fill.extend_from_slice(&0.5_f32.to_le_bytes());
    fill.extend_from_slice(&4_u32.to_le_bytes());
    for value in points {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let mut closed = Vec::new();
    closed.extend_from_slice(&0.5_f32.to_le_bytes());
    closed.extend_from_slice(&4_u32.to_le_bytes());
    for value in points {
        closed.extend_from_slice(&value.to_le_bytes());
    }
    let mut curve = Vec::new();
    curve.extend_from_slice(&0.5_f32.to_le_bytes());
    curve.extend_from_slice(&0_u32.to_le_bytes());
    curve.extend_from_slice(&3_u32.to_le_bytes());
    curve.extend_from_slice(&4_u32.to_le_bytes());
    for value in points {
        curve.extend_from_slice(&value.to_le_bytes());
    }
    let mut bezier = Vec::new();
    bezier.extend_from_slice(&4_u32.to_le_bytes());
    for value in points {
        bezier.extend_from_slice(&value.to_le_bytes());
    }
    for (label, record) in [
        (
            "fill-closed-curve",
            plus_comment(&[header.clone(), plus_record(0x4016, 0x8000, &fill)]),
        ),
        (
            "draw-closed-curve",
            plus_comment(&[
                header.clone(),
                plus_record(0x4008, 0x0201, &pen),
                plus_record(0x4017, 0x0001, &closed),
            ]),
        ),
        (
            "draw-curve",
            plus_comment(&[
                header.clone(),
                plus_record(0x4008, 0x0201, &pen),
                plus_record(0x4018, 0x0001, &curve),
            ]),
        ),
        (
            "draw-beziers",
            plus_comment(&[
                header,
                plus_record(0x4008, 0x0201, &pen),
                plus_record(0x4019, 0x0001, &bezier),
            ]),
        ),
    ] {
        let (picture, _) = read(&emf(&[record, eof()]));
        assert_eq!(picture.items.len(), 1, "{label}");
        let shape = shape(&picture.items[0]);
        if label == "fill-closed-curve" {
            assert_eq!(shape.fill, Some(Paint::Color(Rgba::new(0, 128, 0, 255))));
        } else {
            assert!(shape.fill.is_none(), "{label}");
            assert!(shape.stroke.is_some(), "{label}");
        }
        let bounds = path(shape).bounds().expect("the curve has bounds");
        assert!(bounds.width > 0.0 && bounds.height > 0.0, "{label}");
    }
}

#[test]
fn emf_plus_pen_line_styles_and_custom_dashes_reach_strokes() {
    fn pen(flags: u32, width: f32, line_style: u32, offset: Option<f32>, dash: &[f32]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&flags.to_le_bytes());
        data.extend_from_slice(&2_u32.to_le_bytes());
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&line_style.to_le_bytes());
        if let Some(offset) = offset {
            data.extend_from_slice(&offset.to_le_bytes());
            data.extend_from_slice(&(dash.len() as u32).to_le_bytes());
            for value in dash {
                data.extend_from_slice(&value.to_le_bytes());
            }
        }
        data.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&0xFF00_00FF_u32.to_le_bytes());
        data
    }
    fn lines(count: u32) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&count.to_le_bytes());
        for value in [0.0_f32, 0.0, 20.0, 0.0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data
    }
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    for (label, pen_data, expected, expected_offset) in [
        ("dash", pen(0x20, 2.0, 1, None, &[]), vec![6.0, 2.0], 0.0),
        (
            "custom",
            pen(0x1A0, 2.0, 5, Some(1.5), &[2.0, 1.0, 3.0]),
            vec![4.0, 2.0, 6.0],
            3.0,
        ),
    ] {
        let stream = plus_comment(&[
            header.clone(),
            plus_record(0x4008, 0x0201, &pen_data),
            plus_record(0x400D, 0x0001, &lines(2)),
        ]);
        let (picture, _) = read(&emf(&[stream, eof()]));
        assert_eq!(picture.items.len(), 1, "{label}");
        let stroke = shape(&picture.items[0])
            .stroke
            .as_ref()
            .expect("the pen draws a line");
        assert_eq!(stroke.style.width, 2.0, "{label}");
        assert_eq!(stroke.style.dash, expected, "{label}");
        assert_eq!(stroke.style.dash_offset, expected_offset, "{label}");
    }
}

#[test]
fn emf_plus_pen_caps_joins_and_miter_limits_reach_strokes() {
    let mut data = Vec::new();
    data.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    data.extend_from_slice(&0_u32.to_le_bytes());
    data.extend_from_slice(&0x1E_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    data.extend_from_slice(&2.0_f32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&4.0_f32.to_le_bytes());
    data.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    data.extend_from_slice(&0_u32.to_le_bytes());
    data.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    let mut lines = Vec::new();
    lines.extend_from_slice(&2_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 20.0, 0.0] {
        lines.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0201, &data),
        plus_record(0x400D, 0x0001, &lines),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let stroke = shape(&picture.items[0])
        .stroke
        .as_ref()
        .expect("the pen draws a line");
    assert_eq!(stroke.style.cap, ofdbox_folio_ir::LineCap::Round);
    assert_eq!(stroke.style.join, ofdbox_folio_ir::LineJoin::Bevel);
    assert_eq!(stroke.style.miter_limit, 4.0);
}

#[test]
fn emf_plus_hatch_brushes_fill_polygons_ellipses_and_paths() {
    let mut brush = Vec::new();
    brush.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    brush.extend_from_slice(&1_u32.to_le_bytes());
    brush.extend_from_slice(&0_u32.to_le_bytes());
    brush.extend_from_slice(&0xFF00_8000_u32.to_le_bytes());
    brush.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut polygon = Vec::new();
    polygon.extend_from_slice(&1_u32.to_le_bytes());
    polygon.extend_from_slice(&3_u32.to_le_bytes());
    for value in [10.0_f32, 10.0, 20.0, 10.0, 15.0, 20.0] {
        polygon.extend_from_slice(&value.to_le_bytes());
    }
    let mut ellipse = Vec::new();
    ellipse.extend_from_slice(&1_u32.to_le_bytes());
    for value in [10.0_f32, 10.0, 20.0, 20.0] {
        ellipse.extend_from_slice(&value.to_le_bytes());
    }
    let mut path_data = Vec::new();
    path_data.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    path_data.extend_from_slice(&4_u32.to_le_bytes());
    path_data.extend_from_slice(&0_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 10.0, 0.0, 10.0, 10.0, 0.0, 10.0] {
        path_data.extend_from_slice(&value.to_le_bytes());
    }
    path_data.extend_from_slice(&[0, 1, 1, 1]);
    for (label, record) in [
        (
            "polygon",
            plus_comment(&[
                header.clone(),
                plus_record(0x4008, 0x0101, &brush),
                plus_record(0x400C, 0x0000, &polygon),
            ]),
        ),
        (
            "ellipse",
            plus_comment(&[
                header.clone(),
                plus_record(0x4008, 0x0101, &brush),
                plus_record(0x400E, 0x0000, &ellipse),
            ]),
        ),
        (
            "path",
            plus_comment(&[
                header,
                plus_record(0x4008, 0x0101, &brush),
                plus_record(0x4008, 0x0302, &path_data),
                plus_record(0x4014, 0x0002, &1_u32.to_le_bytes()),
            ]),
        ),
    ] {
        let (picture, _) = read(&emf(&[record, eof()]));
        assert_eq!(picture.items.len(), 2, "{label}");
        let ComposedItem::Group(pattern) = &picture.items[1] else {
            panic!("{label}: expected a pattern group");
        };
        assert!(pattern.clip.is_some(), "{label}: pattern is clipped");
        let lines = shape(&pattern.children[0]);
        assert!(lines.fill.is_none(), "{label}: pattern has no fill");
        assert_eq!(
            lines.stroke.as_ref().map(|stroke| &stroke.paint),
            Some(&Paint::Color(Rgba::new(0x00, 0x80, 0x00, 255))),
            "{label}: pattern stroke"
        );
        assert!(!path(lines).is_empty(), "{label}: pattern draws lines");
    }
}

#[test]
fn emf_plus_page_scale_and_world_transforms_affect_later_draws() {
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 10.0, 10.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let scale = 2.0_f32.to_le_bytes();
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4030, 0x0002, &scale),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let scaled = shape(&picture.items[0]);
    assert_eq!((scaled.transform.a, scaled.transform.d), (2.0, 2.0));
    assert_eq!((scaled.transform.e, scaled.transform.f), (-0.5, -0.5));

    let mut translate = Vec::new();
    translate.extend_from_slice(&10.0_f32.to_le_bytes());
    translate.extend_from_slice(&20.0_f32.to_le_bytes());
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x402D, 0x2000, &translate),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let shifted = shape(&picture.items[0]);
    assert_eq!((shifted.transform.e, shifted.transform.f), (9.5, 19.5));
}

#[test]
fn emf_plus_offset_clip_shifts_the_active_clip() {
    let mut clip = Vec::new();
    for value in [0.0_f32, 0.0, 10.0, 10.0] {
        clip.extend_from_slice(&value.to_le_bytes());
    }
    let mut offset = Vec::new();
    offset.extend_from_slice(&5.0_f32.to_le_bytes());
    offset.extend_from_slice(&0.0_f32.to_le_bytes());
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 20.0, 20.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4032, 0x0000, &clip),
        plus_record(0x4035, 0, &offset),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let ComposedItem::Group(group) = picture.items.last().expect("clipped draw") else {
        panic!("expected a clip group");
    };
    assert_eq!(group.children.len(), 1);
    let clip = group.clip.as_ref().expect("the group carries a clip");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (4.5, -0.5, 10.0, 10.0)
    );
}

#[test]
fn emf_plus_clip_union_xor_and_complement_use_clipped_terms() {
    fn shape_count(items: &[ComposedItem]) -> usize {
        items
            .iter()
            .map(|item| match item {
                ComposedItem::Group(group) => shape_count(&group.children),
                ComposedItem::Shape(_) => 1,
                _ => 0,
            })
            .sum()
    }
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut first = Vec::new();
    for value in [0.0_f32, 0.0, 10.0, 10.0] {
        first.extend_from_slice(&value.to_le_bytes());
    }
    let mut second = Vec::new();
    for value in [5.0_f32, 5.0, 10.0, 10.0] {
        second.extend_from_slice(&value.to_le_bytes());
    }
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 20.0, 20.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }

    let stream = plus_comment(&[
        header.clone(),
        plus_record(0x4032, 0x0000, &first),
        plus_record(0x4032, 2 << 8, &second),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(shape_count(&picture.items), 2);
    let groups: Vec<&ofdbox_folio_ir::ComposedGroup> = picture
        .items
        .iter()
        .filter_map(|item| match item {
            ComposedItem::Group(group) if !group.children.is_empty() => Some(group),
            _ => None,
        })
        .collect();
    assert_eq!(groups.len(), 2);
    let ComposedItem::Group(complement) = &groups[1].children[0] else {
        panic!("the second union term must exclude the first one");
    };
    assert_eq!(
        complement.clip.as_ref().map(|clip| clip.rule),
        Some(FillRule::EvenOdd)
    );
    for (group, expected) in groups.iter().zip([&first, &second]) {
        let bounds = group
            .clip
            .as_ref()
            .and_then(|clip| clip.path.bounds())
            .expect("union clip bounds");
        let x = f32::from_le_bytes(expected[0..4].try_into().unwrap());
        let y = f32::from_le_bytes(expected[4..8].try_into().unwrap());
        assert_eq!(
            (bounds.x + 0.5, bounds.y + 0.5),
            (f64::from(x), f64::from(y))
        );
    }

    let stream = plus_comment(&[
        header.clone(),
        plus_record(0x4032, 0x0000, &first),
        plus_record(0x4032, 3 << 8, &second),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(shape_count(&picture.items), 2);
    let groups: Vec<&ofdbox_folio_ir::ComposedGroup> = picture
        .items
        .iter()
        .filter_map(|item| match item {
            ComposedItem::Group(group) if !group.children.is_empty() => Some(group),
            _ => None,
        })
        .collect();
    assert_eq!(groups.len(), 2);
    for group in groups {
        assert!(group.clip.is_some());
        assert_eq!(group.children.len(), 1);
        let ComposedItem::Group(complement) = &group.children[0] else {
            panic!("expected the complement clip");
        };
        assert_eq!(
            complement.clip.as_ref().map(|clip| clip.rule),
            Some(FillRule::EvenOdd)
        );
    }

    let stream = plus_comment(&[
        header,
        plus_record(0x4032, 0x0000, &first),
        plus_record(0x4032, 5 << 8, &second),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(shape_count(&picture.items), 1);
    let group = picture
        .items
        .iter()
        .find_map(|item| match item {
            ComposedItem::Group(group) if !group.children.is_empty() => Some(group),
            _ => None,
        })
        .expect("expected a complement clip group");
    let bounds = group
        .clip
        .as_ref()
        .and_then(|clip| clip.path.bounds())
        .expect("complement clip bounds");
    assert_eq!((bounds.x + 0.5, bounds.y + 0.5), (5.0, 5.0));
    let ComposedItem::Group(complement) = &group.children[0] else {
        panic!("expected the excluded complement clip");
    };
    assert_eq!(
        complement.clip.as_ref().map(|clip| clip.rule),
        Some(FillRule::EvenOdd)
    );
}

#[test]
fn emf_plus_clip_rect_nests_following_draws_and_reset_ends_it() {
    let mut red = Vec::new();
    red.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    red.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 20.0, 20.0] {
        red.extend_from_slice(&value.to_le_bytes());
    }
    let mut green = Vec::new();
    green.extend_from_slice(&0xFF00_FF00_u32.to_le_bytes());
    green.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 5.0, 5.0] {
        green.extend_from_slice(&value.to_le_bytes());
    }
    let mut clip = Vec::new();
    for value in [0.0_f32, 0.0, 10.0, 10.0] {
        clip.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4032, 0x0000, &clip),
        plus_record(0x400A, 0x8000, &red),
        plus_record(0x4031, 0, &[]),
        plus_record(0x400A, 0x8000, &green),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 2);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the clipped draw in a group");
    };
    assert!(group.clip.is_some(), "the group carries the clip path");
    assert_eq!(group.children.len(), 1);
    let clipped = shape(&group.children[0]);
    assert_eq!(clipped.fill, Some(Paint::Color(Rgba::new(255, 0, 0, 255))));
    let unclipped = shape(&picture.items[1]);
    assert_eq!(
        unclipped.fill,
        Some(Paint::Color(Rgba::new(0, 255, 0, 255)))
    );
}

#[test]
fn emf_plus_large_path_objects_do_not_panic() {
    let count = 5000_u32;
    let mut object = vec![0x02, 0x10, 0xC0, 0xDB];
    object.extend_from_slice(&count.to_le_bytes());
    object.extend_from_slice(&0x4000_u32.to_le_bytes());
    for index in 0..count {
        let x = (index % 100) as i16;
        let y = (index / 100) as i16;
        object.extend_from_slice(&x.to_le_bytes());
        object.extend_from_slice(&y.to_le_bytes());
    }
    object.extend(std::iter::repeat_n(1_u8, count as usize));
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0303, &object),
        plus_record(0x4014, 0x8003, &0xFF00_00FF_u32.to_le_bytes()),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let filled = shape(&picture.items[0]);
    assert_eq!(filled.fill, Some(Paint::Color(Rgba::new(0, 0, 255, 255))));
}

#[test]
fn emf_plus_continued_path_objects_are_reassembled() {
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&4_u32.to_le_bytes());
    object.extend_from_slice(&0_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 10.0, 0.0, 10.0, 10.0, 0.0, 10.0] {
        object.extend_from_slice(&value.to_le_bytes());
    }
    object.extend_from_slice(&[0, 1, 1, 1]);
    let total = (object.len() as u32).to_le_bytes();
    let split = 20;
    let mut first = total.to_vec();
    first.extend_from_slice(&object[..split]);
    let mut second = total.to_vec();
    second.extend_from_slice(&object[split..]);
    let fill = 0xFF00_00FF_u32.to_le_bytes();
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x8303, &first),
        plus_record(0x4008, 0x8303, &second),
        plus_record(0x4014, 0x8003, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let shape = shape(&picture.items[0]);
    assert_eq!(shape.fill, Some(Paint::Color(Rgba::new(0, 0, 255, 255))));
    let bounds = path(shape).bounds().expect("the filled path has bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0.0, 0.0, 10.0, 10.0)
    );
    assert_eq!((shape.transform.e, shape.transform.f), (-0.5, -0.5));
}

#[test]
fn emf_plus_draw_string_emits_text_in_its_layout_rectangle() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&1_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    data.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 100.0, 30.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for unit in "Hi".encode_utf16() {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the layout clip group");
    };
    assert!(group.clip.is_some());
    let text = shape(&group.children[0]);
    assert_eq!((text.transform.e, text.transform.f), (9.5, 19.5));
    let paragraph = paragraph(text);
    assert_eq!(paragraph.style.align, ofdbox_folio_ir::Align::Left);
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "Hi");
    assert_eq!(run.style.family.name, "ARIAL");
    assert!(run.style.bold);
    assert_eq!(run.style.color, Rgba::new(255, 0, 0, 255));
    assert_eq!(run.style.size, Twips::from_mm(4.0));
}

#[test]
fn emf_plus_draw_string_honours_rtl_and_vertical_direction() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&0_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&3_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 100.0, 30.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for unit in "abc".encode_utf16() {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    let header = [0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0];
    let make_format = |flags: u32| {
        let mut format = vec![0x02, 0x10, 0xC0, 0xDB];
        format.extend_from_slice(&flags.to_le_bytes());
        format.extend_from_slice(&[0_u8; 52]);
        format
    };
    let rtl = make_format(0x5001);
    let stream = plus_comment(&[
        plus_record(0x4001, 1, &header),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &rtl),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let text = shape(&picture.items[0]);
    let paragraph = paragraph(text);
    assert_eq!(paragraph.style.align, ofdbox_folio_ir::Align::Right);
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "cba");

    let vertical = make_format(0x5002);
    let stream = plus_comment(&[
        plus_record(0x4001, 1, &header),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &vertical),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let text = shape(&picture.items[0]);
    assert!(text.transform.b.abs() > 0.9);
    assert!(text.transform.c.abs() > 0.9);
}

#[test]
fn emf_plus_draw_string_uses_string_format_alignment() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&0_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);
    let mut format = vec![0x02, 0x10, 0xC0, 0xDB];
    format.extend_from_slice(&[0_u8; 8]);
    format.extend_from_slice(&1_u32.to_le_bytes());
    format.extend_from_slice(&1_u32.to_le_bytes());
    format.extend_from_slice(&[0_u8; 40]);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFF00_0000_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 100.0, 30.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for unit in "Hi".encode_utf16() {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the layout clip group");
    };
    let text = shape(&group.children[0]);
    let paragraph = paragraph(text);
    assert_eq!(paragraph.style.align, ofdbox_folio_ir::Align::Center);
    assert_eq!(
        text.text.as_ref().expect("text flow").anchor,
        ofdbox_folio_ir::VerticalAlign::Center
    );
    assert_eq!((text.transform.e, text.transform.f), (9.5, 19.5));
}

#[test]
fn emf_plus_draw_string_applies_margins_tracking_trimming_and_tabs() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&0_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);

    let mut format = Vec::new();
    format.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    format.extend_from_slice(&0x1000_u32.to_le_bytes());
    format.extend_from_slice(&0_u32.to_le_bytes());
    format.extend_from_slice(&0_u32.to_le_bytes());
    format.extend_from_slice(&0_u32.to_le_bytes());
    format.extend_from_slice(&0_u32.to_le_bytes());
    format.extend_from_slice(&0_u32.to_le_bytes());
    format.extend_from_slice(&0.0_f32.to_le_bytes());
    format.extend_from_slice(&0_i32.to_le_bytes());
    format.extend_from_slice(&3.0_f32.to_le_bytes());
    format.extend_from_slice(&2.0_f32.to_le_bytes());
    format.extend_from_slice(&1.5_f32.to_le_bytes());
    format.extend_from_slice(&3_u32.to_le_bytes());
    format.extend_from_slice(&2_i32.to_le_bytes());
    format.extend_from_slice(&0_i32.to_le_bytes());
    format.extend_from_slice(&5.0_f32.to_le_bytes());
    format.extend_from_slice(&15.0_f32.to_le_bytes());

    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&10_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 20.0, 30.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for unit in "abcdefghij".encode_utf16() {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the layout clip group");
    };
    let text = shape(&group.children[0]);
    let paragraph = paragraph(text);
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "a...");
    assert_eq!(run.style.letter_spacing, Twips::from_mm(1.0));
    assert_eq!(paragraph.style.tabs.len(), 2);
    assert_eq!(paragraph.style.tabs[0].position, Twips::from_mm(5.0));
    assert_eq!(paragraph.style.tabs[1].position, Twips::from_mm(15.0));
    let flow = text.text.as_ref().expect("text flow");
    assert_eq!(flow.wrap, ofdbox_folio_ir::BoxWrap::NoWrap);
}

#[test]
fn emf_plus_draw_string_wraps_and_honours_no_clip() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&0_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    data.extend_from_slice(&1_u32.to_le_bytes());
    data.extend_from_slice(&7_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 100.0, 30.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for unit in "one two".encode_utf16() {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    let mut format = vec![0x02, 0x10, 0xC0, 0xDB];
    format.extend_from_slice(&[0_u8; 8]);
    format.extend_from_slice(&[0_u8; 48]);
    let mut stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the layout clip group");
    };
    let text = shape(&group.children[0]);
    assert_eq!(
        text.text.as_ref().expect("text flow").wrap,
        ofdbox_folio_ir::BoxWrap::Wrap
    );

    format[4..8].copy_from_slice(&0x5000_u32.to_le_bytes());
    stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 1);
    let text = shape(&picture.items[0]);
    assert_eq!(
        text.text.as_ref().expect("text flow").wrap,
        ofdbox_folio_ir::BoxWrap::NoWrap
    );

    format[4..8].copy_from_slice(&0x1000_u32.to_le_bytes());
    stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(
        matches!(picture.items[0], ComposedItem::Group(_)),
        "NoWrap without NoClip still clips the layout rectangle"
    );

    format[4..8].copy_from_slice(&0x1004_u32.to_le_bytes());
    stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4008, 0x0701, &format),
        plus_record(0x401C, 0x8004, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(
        matches!(picture.items[0], ComposedItem::Shape(_)),
        "FitBlackBox allows glyphs to overhang without the clip group"
    );
}

#[test]
fn emf_plus_draw_image_points_draws_a_compressed_bitmap() {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&2_u32.to_be_bytes());
    png.extend_from_slice(&3_u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&[0_u8; 16]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&png);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 2.0, 3.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&3_u32.to_le_bytes());
    for (x, y) in [(10.0_f32, 20.0_f32), (20.0, 20.0), (10.0, 50.0)] {
        data.extend_from_slice(&x.to_le_bytes());
        data.extend_from_slice(&y.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0505, &object),
        plus_record(0x401B, 0x0005, &data),
    ]);
    let (picture, store) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Image(image) = &picture.items[0] else {
        panic!("expected an image");
    };
    assert_eq!((image.rect.x, image.rect.y), (0.0, 0.0));
    assert_eq!((image.rect.width, image.rect.height), (2.0, 3.0));
    assert_eq!(
        (
            image.transform.a,
            image.transform.b,
            image.transform.c,
            image.transform.d
        ),
        (5.0, 0.0, 0.0, 10.0)
    );
    assert_eq!((image.transform.e, image.transform.f), (9.5, 19.5));
    let asset = store.image(image.asset).expect("the image is registered");
    assert_eq!((asset.pixel_width, asset.pixel_height), (2, 3));
}

#[test]
fn emf_plus_draw_image_points_crops_a_bitmap_source_rectangle() {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&4_u32.to_be_bytes());
    png.extend_from_slice(&4_u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&[0_u8; 16]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&png);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    for value in [1.0_f32, 1.0, 2.0, 1.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&3_u32.to_le_bytes());
    for (x, y) in [(10.0_f32, 20.0_f32), (30.0, 20.0), (10.0, 40.0)] {
        data.extend_from_slice(&x.to_le_bytes());
        data.extend_from_slice(&y.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0505, &object),
        plus_record(0x401B, 0x0005, &data),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    assert_eq!(picture.items.len(), 1);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the crop clip group");
    };
    let clip = group.clip.as_ref().expect("the crop is clipped");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (9.5, 19.5, 20.0, 20.0)
    );
    let ComposedItem::Image(image) = &group.children[0] else {
        panic!("expected the clipped image");
    };
    assert_eq!(
        (
            image.rect.x,
            image.rect.y,
            image.rect.width,
            image.rect.height
        ),
        (0.0, 0.0, 4.0, 4.0)
    );
    assert_eq!(
        (
            image.transform.a,
            image.transform.b,
            image.transform.c,
            image.transform.d
        ),
        (10.0, 0.0, 0.0, 20.0)
    );
    assert_eq!((image.transform.e, image.transform.f), (-0.5, -0.5));
}

#[test]
fn emf_plus_draw_image_scales_a_compressed_bitmap_into_a_rectangle() {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&2_u32.to_be_bytes());
    png.extend_from_slice(&3_u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&[0_u8; 16]);
    object.extend_from_slice(&1_u32.to_le_bytes());
    object.extend_from_slice(&png);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 2.0, 3.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    for value in [10.0_f32, 20.0, 40.0, 60.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0505, &object),
        plus_record(0x401A, 0x0005, &data),
    ]);
    let (picture, store) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Image(image) = &picture.items[0] else {
        panic!("expected an image");
    };
    assert_eq!((image.rect.width, image.rect.height), (2.0, 3.0));
    assert_eq!(
        (
            image.transform.a,
            image.transform.b,
            image.transform.c,
            image.transform.d
        ),
        (20.0, 0.0, 0.0, 20.0)
    );
    assert_eq!((image.transform.e, image.transform.f), (9.5, 19.5));
    let asset = store.image(image.asset).expect("the image is registered");
    assert_eq!((asset.pixel_width, asset.pixel_height), (2, 3));
}

#[test]
fn emf_plus_draw_image_points_places_an_embedded_metafile() {
    let nested = emf(&[stretch_dibits(0, 0), eof()]);
    let mut object = Vec::new();
    object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    object.extend_from_slice(&2_u32.to_le_bytes());
    object.extend_from_slice(&4_u32.to_le_bytes());
    object.extend_from_slice(&(nested.len() as u32).to_le_bytes());
    object.extend_from_slice(&nested);
    let mut data = Vec::new();
    data.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    data.extend_from_slice(&2_u32.to_le_bytes());
    for value in [10.0_f32, 20.0, 50.0, 50.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&3_u32.to_le_bytes());
    for (x, y) in [(100.0_f32, 200.0_f32), (300.0, 200.0), (100.0, 400.0)] {
        data.extend_from_slice(&x.to_le_bytes());
        data.extend_from_slice(&y.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0505, &object),
        plus_record(0x401B, 0x0005, &data),
    ]);
    let (picture, store) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the cropped metafile in a group");
    };
    assert!(
        group.clip.is_some(),
        "the source rectangle defines the clip"
    );
    assert_eq!(
        (
            group.transform.a,
            group.transform.b,
            group.transform.c,
            group.transform.d
        ),
        (4.0, 0.0, 0.0, 4.0)
    );
    assert_eq!((group.transform.e, group.transform.f), (59.5, 119.5));
    assert!(!group.children.is_empty());
    let clip = group.clip.as_ref().expect("clip");
    let bounds = clip.path.bounds().expect("clip bounds");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (99.5, 199.5, 200.0, 200.0)
    );
    assert!(!store.images().collect::<Vec<_>>().is_empty());
}

#[test]
fn emf_plus_set_clip_path_excludes_the_path() {
    let mut path_object = Vec::new();
    path_object.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    path_object.extend_from_slice(&4_u32.to_le_bytes());
    path_object.extend_from_slice(&0_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 10.0, 0.0, 10.0, 10.0, 0.0, 10.0] {
        path_object.extend_from_slice(&value.to_le_bytes());
    }
    path_object.extend_from_slice(&[0, 1, 1, 1]);
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 20.0, 20.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0300, &path_object),
        plus_record(0x4033, 0x0400, &[]),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.skipped, 0);
    let ComposedItem::Group(group) = &picture.items[0] else {
        panic!("expected the excluded draw in a group");
    };
    let clip = group.clip.as_ref().expect("the group carries a clip");
    assert_eq!(clip.rule, ofdbox_folio_ir::FillRule::EvenOdd);
    assert_eq!(group.children.len(), 1);
    let shape = shape(&group.children[0]);
    assert_eq!(shape.fill, Some(Paint::Color(Rgba::new(255, 0, 0, 255))));
}

#[test]
fn emf_plus_unsupported_records_do_not_discard_a_pure_stream() {
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let mut fill = Vec::new();
    fill.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    fill.extend_from_slice(&1_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 10.0, 10.0] {
        fill.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        header,
        plus_record(0x4027, 0, &[]),
        plus_record(0x400A, 0x8000, &fill),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(!picture.diagnostics.emf_plus_fallback);
    assert_eq!(picture.items.len(), 1);
    let filled = shape(&picture.items[0]);
    assert_eq!(filled.fill, Some(Paint::Color(Rgba::new(255, 0, 0, 255))));
    assert_eq!(
        picture.diagnostics.emf_plus_skipped_records.get(&0x4027),
        Some(&1)
    );
}

#[test]
fn emf_plus_reports_legacy_fallback_and_skipped_records() {
    let header = plus_record(
        0x4001,
        1,
        &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
    );
    let get_dc = plus_comment(&[header.clone(), plus_record(0x4004, 0, &[])]);
    let rectangle = record(43, &[10, 20, 30, 40]);
    let (picture, _) = read(&emf(&[get_dc, rectangle.clone(), eof()]));
    assert!(!picture.diagnostics.emf_plus_fallback);
    assert_eq!(picture.diagnostics.legacy_fallback_records, 1);
    assert_eq!(picture.diagnostics.legacy_fallback_kinds.get(&43), Some(&1));

    let unsupported = plus_comment(&[header, plus_record(0x4037, 0, &[])]);
    let (picture, _) = read(&emf(&[unsupported, eof()]));
    assert_eq!(picture.skipped, 1);
    assert_eq!(
        picture.diagnostics.emf_plus_skipped_records.get(&0x4037),
        Some(&1)
    );

    let mut texture = vec![0x02, 0x10, 0xC0, 0xDB];
    texture.extend_from_slice(&2_u32.to_le_bytes());
    let unsupported = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0101, &texture),
    ]);
    let (picture, _) = read(&emf(&[unsupported, rectangle, eof()]));
    assert!(picture.diagnostics.emf_plus_fallback);
}

#[test]
fn glyph_index_text_paths_are_reported() {
    let mut glyph = text(Point::new(5.0, 15.0), "Hi");
    glyph[52..56].copy_from_slice(&0x10_u32.to_le_bytes());
    let (picture, _) = read(&emf(&[glyph, eof()]));
    assert!(picture.items.is_empty());
    assert_eq!(picture.skipped, 1);
    assert_eq!(picture.diagnostics.glyph_index_text, 1);

    let mut driver = Vec::new();
    driver.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    driver.extend_from_slice(&0_u32.to_le_bytes());
    driver.extend_from_slice(&0_u32.to_le_bytes());
    driver.extend_from_slice(&2_u32.to_le_bytes());
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4036, 0x8004, &driver),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert!(picture.items.is_empty());
    assert_eq!(picture.skipped, 1);
    assert_eq!(picture.diagnostics.glyph_index_text, 1);
    assert_eq!(
        picture.diagnostics.emf_plus_skipped_records.get(&0x4036),
        Some(&1)
    );
}

#[test]
fn legacy_glyph_index_text_uses_a_font_source() {
    struct MapGlyphs;
    impl ofdbox_folio_metafile::GlyphTextSource for MapGlyphs {
        fn glyph_text(
            &mut self,
            _face: &str,
            _bold: bool,
            _italic: bool,
            glyph: u16,
        ) -> Option<String> {
            match glyph {
                42 => Some("A".to_owned()),
                43 => Some("B".to_owned()),
                _ => None,
            }
        }
    }
    let mut glyph = text(Point::new(5.0, 15.0), "\u{002A}\u{002B}");
    glyph[52..56].copy_from_slice(&0x10_u32.to_le_bytes());
    let bytes = emf(&[glyph, eof()]);
    let mut store = ResourceStore::default();
    let mut mapper = MapGlyphs;
    let picture = ofdbox_folio_metafile::read_with_glyphs(
        &bytes,
        &mut |image| store.add_image(image),
        &mut mapper,
    )
    .expect("the fixture is a metafile");
    assert_eq!(picture.diagnostics.glyph_index_text, 0);
    assert_eq!(picture.items.len(), 1);
    let paragraph = paragraph(shape(&picture.items[0]));
    let Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a text run");
    };
    assert_eq!(run.text, "AB");
}

#[test]
fn emf_plus_custom_end_cap_draws_the_fill_path_at_a_path_end() {
    let mut cap_path = Vec::new();
    cap_path.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    cap_path.extend_from_slice(&3_u32.to_le_bytes());
    cap_path.extend_from_slice(&0_u32.to_le_bytes());
    for (x, y) in [(6.667_f32, -13.333_f32), (0.0, 0.0), (-6.667, -13.333)] {
        cap_path.extend_from_slice(&x.to_le_bytes());
        cap_path.extend_from_slice(&y.to_le_bytes());
    }
    cap_path.extend_from_slice(&[0, 1, 0x81, 0]);

    let mut cap = Vec::new();
    cap.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    cap.extend_from_slice(&0_u32.to_le_bytes());
    cap.extend_from_slice(&1_u32.to_le_bytes());
    cap.extend_from_slice(&0_u32.to_le_bytes());
    cap.extend_from_slice(&0.0_f32.to_le_bytes());
    for _ in 0..3 {
        cap.extend_from_slice(&0_u32.to_le_bytes());
    }
    cap.extend_from_slice(&1.0_f32.to_le_bytes());
    cap.extend_from_slice(&1.0_f32.to_le_bytes());
    cap.extend_from_slice(&[0_u8; 16]);
    cap.extend_from_slice(&(cap_path.len() as u32).to_le_bytes());
    cap.extend_from_slice(&cap_path);

    let mut pen = Vec::new();
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0x1004_u32.to_le_bytes());
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&1.0_f32.to_le_bytes());
    pen.extend_from_slice(&255_u32.to_le_bytes());
    pen.extend_from_slice(&(cap.len() as u32).to_le_bytes());
    pen.extend_from_slice(&cap);
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB, 0, 0, 0, 0, 0xFF, 0, 0, 0xFF]);

    let mut line = Vec::new();
    line.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    line.extend_from_slice(&2_u32.to_le_bytes());
    line.extend_from_slice(&0_u32.to_le_bytes());
    for (x, y) in [(0.0_f32, 0.0_f32), (100.0, 0.0)] {
        line.extend_from_slice(&x.to_le_bytes());
        line.extend_from_slice(&y.to_le_bytes());
    }
    line.extend_from_slice(&[0, 1]);

    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0201, &pen),
        plus_record(0x4008, 0x0303, &line),
        plus_record(0x4015, 0x0003, &1_u32.to_le_bytes()),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 2);
    let line_shape = shape(&picture.items[0]);
    assert!(line_shape.stroke.is_some());
    let cap_shape = shape(&picture.items[1]);
    assert_eq!(
        cap_shape.fill,
        Some(Paint::Color(Rgba::new(0, 0, 255, 255)))
    );
    let bounds = path(cap_shape).bounds().expect("the arrow cap has bounds");
    assert!((bounds.x - 86.667).abs() < 0.01);
    assert!((bounds.width - 13.333).abs() < 0.01);
    assert!((bounds.height - 13.334).abs() < 0.02);
}

#[test]
fn emf_plus_draw_lines_uses_arrow_start_and_end_caps() {
    let mut cap = Vec::new();
    cap.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    cap.extend_from_slice(&1_u32.to_le_bytes());
    cap.extend_from_slice(&10.0_f32.to_le_bytes());
    cap.extend_from_slice(&10.0_f32.to_le_bytes());
    cap.extend_from_slice(&0.0_f32.to_le_bytes());
    cap.extend_from_slice(&1_u32.to_le_bytes());
    for _ in 0..3 {
        cap.extend_from_slice(&0_u32.to_le_bytes());
    }
    cap.extend_from_slice(&1.0_f32.to_le_bytes());
    cap.extend_from_slice(&1.0_f32.to_le_bytes());
    cap.extend_from_slice(&[0_u8; 16]);

    let mut pen = Vec::new();
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&0x1804_u32.to_le_bytes());
    pen.extend_from_slice(&0_u32.to_le_bytes());
    pen.extend_from_slice(&1.0_f32.to_le_bytes());
    pen.extend_from_slice(&255_u32.to_le_bytes());
    pen.extend_from_slice(&(cap.len() as u32).to_le_bytes());
    pen.extend_from_slice(&cap);
    pen.extend_from_slice(&(cap.len() as u32).to_le_bytes());
    pen.extend_from_slice(&cap);
    pen.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB, 0, 0, 0, 0, 0xFF, 0, 0, 0xFF]);

    let mut lines = Vec::new();
    lines.extend_from_slice(&2_u32.to_le_bytes());
    for value in [0.0_f32, 0.0, 100.0, 0.0] {
        lines.extend_from_slice(&value.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0201, &pen),
        plus_record(0x400D, 0x0001, &lines),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 3);
    assert!(shape(&picture.items[0]).stroke.is_some());
    let start = path(shape(&picture.items[1]))
        .bounds()
        .expect("start arrow bounds");
    let end = path(shape(&picture.items[2]))
        .bounds()
        .expect("end arrow bounds");
    assert!((start.x - 0.0).abs() < 0.01);
    assert!((start.width - 10.0).abs() < 0.01);
    assert!((end.x - 90.0).abs() < 0.01);
}

#[test]
fn emf_plus_draw_driver_string_recovers_glyph_indices_from_a_font_source() {
    struct MapGlyphs;
    impl ofdbox_folio_metafile::GlyphTextSource for MapGlyphs {
        fn glyph_text(
            &mut self,
            face: &str,
            bold: bool,
            _italic: bool,
            glyph: u16,
        ) -> Option<String> {
            if face == "ARIAL" && bold {
                match glyph {
                    42 => Some("A".to_owned()),
                    43 => Some("B".to_owned()),
                    _ => None,
                }
            } else {
                None
            }
        }
    }

    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&1_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);

    let mut driver = Vec::new();
    driver.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    driver.extend_from_slice(&0_u32.to_le_bytes());
    driver.extend_from_slice(&0_u32.to_le_bytes());
    driver.extend_from_slice(&2_u32.to_le_bytes());
    for glyph in [42_u16, 43] {
        driver.extend_from_slice(&glyph.to_le_bytes());
    }
    for (x, y) in [(10.0_f32, 20.0_f32), (15.0, 20.0)] {
        driver.extend_from_slice(&x.to_le_bytes());
        driver.extend_from_slice(&y.to_le_bytes());
    }
    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4036, 0x8004, &driver),
    ]);
    let bytes = emf(&[stream, eof()]);
    let mut store = ResourceStore::default();
    let mut glyphs = MapGlyphs;
    let picture = ofdbox_folio_metafile::read_with_glyphs(
        &bytes,
        &mut |image| store.add_image(image),
        &mut glyphs,
    )
    .expect("the fixture is a metafile");
    assert_eq!(picture.diagnostics.glyph_index_text, 0);
    assert_eq!(picture.items.len(), 2);
    let texts: Vec<String> = picture
        .items
        .iter()
        .map(|item| {
            let paragraph = paragraph(shape(item));
            let Inline::Text(run) = &paragraph.runs[0] else {
                panic!("expected a text run");
            };
            run.text.clone()
        })
        .collect();
    assert_eq!(texts, ["A", "B"]);
}

#[test]
fn emf_plus_draw_driver_string_emits_positioned_text_runs() {
    let mut font = Vec::new();
    font.extend_from_slice(&[0x02, 0x10, 0xC0, 0xDB]);
    font.extend_from_slice(&4.0_f32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&1_i32.to_le_bytes());
    font.extend_from_slice(&0_u32.to_le_bytes());
    font.extend_from_slice(&5_u32.to_le_bytes());
    for unit in "ARIAL".encode_utf16() {
        font.extend_from_slice(&unit.to_le_bytes());
    }
    font.extend_from_slice(&[0, 0]);

    let mut driver = Vec::new();
    driver.extend_from_slice(&0xFFFF_0000_u32.to_le_bytes());
    driver.extend_from_slice(&1_u32.to_le_bytes());
    driver.extend_from_slice(&0_u32.to_le_bytes());
    driver.extend_from_slice(&2_u32.to_le_bytes());
    for unit in "Hi".encode_utf16() {
        driver.extend_from_slice(&unit.to_le_bytes());
    }
    for (x, y) in [(10.0_f32, 20.0_f32), (15.0, 20.0)] {
        driver.extend_from_slice(&x.to_le_bytes());
        driver.extend_from_slice(&y.to_le_bytes());
    }

    let stream = plus_comment(&[
        plus_record(
            0x4001,
            1,
            &[0x02, 0x10, 0xC0, 0xDB, 1, 0, 0, 0, 96, 0, 0, 0, 96, 0, 0, 0],
        ),
        plus_record(0x4008, 0x0604, &font),
        plus_record(0x4036, 0x8004, &driver),
    ]);
    let (picture, _) = read(&emf(&[stream, eof()]));
    assert_eq!(picture.items.len(), 2);
    let texts: Vec<String> = picture
        .items
        .iter()
        .map(|item| {
            let shape = shape(item);
            let paragraph = paragraph(shape);
            let Inline::Text(run) = &paragraph.runs[0] else {
                panic!("expected a text run");
            };
            assert_eq!(run.style.family.name, "ARIAL");
            assert!(run.style.bold);
            assert_eq!(run.style.color, Rgba::new(255, 0, 0, 255));
            assert_eq!(run.style.size, Twips::from_mm(4.0));
            run.text.clone()
        })
        .collect();
    assert_eq!(texts, ["H", "i"]);
}
