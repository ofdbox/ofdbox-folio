//! Public IR and reader contracts for OFDBox Folio.
//!
//! This crate defines format-neutral types such as Flow IR, Composed IR, Fixed IR,
//! geometry and paint, resource handles, the text layer, and [`DocumentSource`]. It
//! does not depend on any document format library and performs no I/O.
//!
//! The current implementation covers the data model, basic geometry operations,
//! resource deduplication, text hit-testing/selection/search, and page validation;
//! layout algorithms, rendering backends, and format adapters live in other crates.

pub mod asset;
pub mod cff;
pub mod composed;
pub mod fixed;
pub mod flow;
pub mod font;
pub mod geometry;
pub mod merge;
pub mod meta;
pub mod paint;
pub mod path;
pub mod source;
pub mod text;
pub mod units;

pub use asset::{
    AnchorId, AssetId, AttachmentId, CcittImage, FontAsset, ImageAsset, ImageEffect, ImageFormat,
    RawImage, ResourceStore, TemplateId, apply_image_effects, apply_image_mask,
    detect_image_format, image_dimensions,
};
pub use composed::{
    Autofit, BoxWrap, ComposedDocument, ComposedError, ComposedGroup, ComposedImage, ComposedItem,
    ComposedPage, ComposedShape, ComposedTable, FlowBox, Geometry, Insets, TextReflection, WordArt,
    WritingMode,
};
pub use fixed::{
    AnnotationElement, Clip, Destination, Element, EngineInfo, FixedDocument, FontFingerprint,
    Group, ImageElement, LinkArea, MeshFill, MeshPoint, NativeFill, OptionalContentElement,
    OutlineItem, Page, PageInfo, PathElement, PatternFill, PatternReflect, Scene, SoftMask,
    SoftMaskMode, TemplateLayer, TemplateZOrder, TextElement, TilingElement, ValidationError,
};
pub use flow::{
    Align, Attachment, Block, Border, BorderStyle, Cell, CellBorders, Column, ColumnWidth,
    ColumnsBlock, Field, FieldKind, FloatingObject, FlowDocument, FontFamily, HeaderFooter,
    HeaderFooterSet, ImageBlock, Inline, InlineImage, LineNumberRestart, LineNumbering,
    LineSpacing, Link, LinkTarget, ListLevel, ListMarkerFormat, ListRestart, Margins, MathRun,
    NamedStyle, Note, NoteKind, NoteRef, NumberingDefinition, NumberingLevelOverride, PageMark,
    PageNumberFormat, PageSetup, ParaStyle, Paragraph, ParagraphNumbering, ParagraphStyle,
    PositionFrom, Row, RowBlock, RowCell, RowHeightRule, Section, SectionStart,
    SectionVerticalAlignment, StyleSheet, TabAlign, TabLeader, TabStop, Table, TableBorders,
    TableLook, TableStyle, TableStyleConditional, TableStyleRegion, TableWidth, TextOutline,
    TextRun, TextStyle, TocBlock, TocStyle, VMerge, VerticalAlign, WrapMode,
};
pub use font::{FontError, FontProvider, FontRequest, extract_truetype_face, subset_truetype};
pub use geometry::{Matrix, Point, Rect, Rotation, Size};
pub use merge::{CompactLevel, CompactOptions, MergeStats};
pub use meta::{
    AttachmentInfo, DateTime, Diagnostic, DiagnosticCode, Location, Metadata, Report, Severity,
};
pub use paint::{
    BlendMode, ColorSource, ColorSourceSpace, FillRule, GradientExtend, GradientStop,
    ImageColorSpace, LineCap, LineJoin, LinearGradient, Paint, RadialGradient, RadialShading, Rgba,
    SampledTint, Shadow, StrokePaint, StrokeStyle,
};
pub use path::{Path, PathBuilder, PathSegment};
pub use source::{
    AcroFormInfo, AnnotationAction, AnnotationActionValue, AnnotationInfo, DocumentError,
    DocumentInfo, DocumentSource, DssCertificateInfo, DssVriInfo, FieldMdpInfo,
    FixedDocumentSource, FormFieldInfo, FormFieldWidgetInfo, Limits,
    OptionalContentConfigurationInfo, OptionalContentGroupInfo, OptionalContentProperties,
    OptionalContentUsageInfo, OptionalContentUsageValue, OutputIntentInfo, PageError,
    SignatureInfo, SourceFormat,
};
pub use text::{
    Cluster, Glyph, GlyphRun, SearchHit, SearchQuery, Selection, TextItem, TextLayer, TextLine,
    TextPosition, TextRange, equivalent_codepoints, hit_test, search, selection_rects,
    selection_text,
};
pub use units::Twips;
