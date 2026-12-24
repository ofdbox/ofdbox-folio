# Render IR

`RenderPlan` is the page-space display list between Fixed IR and the raster
backends. `PageSnapshot` is the immutable boundary between the document parser
and the renderer.

```text
Document (thread-confined)
  └─ Page
       └─ RenderPlan (page-space commands)
            └─ PageSnapshot { RenderPlan + TextLayer + links + info }
                 ├─ UI: text, search, selection
                 └─ Renderer: raster
```

## Invariants

1. A `RenderPlan` contains only commands that can be rasterized directly in page
   space.
2. A `RenderPlan` is independent of DPI, tile origin and backend.
3. A `RenderPlan` is immutable after construction.
4. `PageSnapshot` is `Send + Sync`; `Document` and `Page` are not required to be.
5. Backends must not walk the semantic `Scene` tree to discover content.
6. `DevicePlan` (a future per-DPI/tile cache) is backend-internal and is not part
   of the public IR.

## Commands

- `PushLayer` / `PopLayer`: clip and group opacity.
- `FillPath` / `StrokePath`: resolved path, transform, paint and fill rule.
- `DrawImage`: image resource, local rect, transform and alpha.
- `DrawText`: font, size, transform, glyph run, fill and stroke.

Commands carry references to shared resources (`Arc<Path>`, `Arc<FontAsset>`,
`Arc<ImageAsset>`, `Arc<GlyphRun>`), never parser-owned state. Every drawing
command also carries page-space bounds; renderers skip commands outside the
current tile before flattening or rasterizing.

## Thread Boundary

`PageSnapshot::from_page` consumes a `Page` on the parser thread and builds the
plan there. Only the resulting snapshot crosses to the UI or a render worker.
This avoids requiring `DocumentSource: Send` or `Page: Send`. The facade exposes
`Document::page_snapshot()`; it parses directly into a snapshot when the page is
not already in the page cache, so the snapshot-only path does not keep a second
Page copy. A small snapshot LRU is kept per document.

## Template Layers

A page can carry shared template layers in `Page.templates`. `Page::composed_scene()`
draws background templates first, then the page body, then foreground templates.
`PageSnapshot::from_page`, `CpuRenderer::render_page`, `TinySkiaRenderer::render_page`
and the wgpu `render_page`/`render_page_region` entry points use that composed scene.
`Page.content` holds only the page body, so callers that render a `Scene` directly
must use `page.composed_scene()` when templates are present.

## Annotation Elements

`Element::Annotation` stores annotation metadata, parameters and an appearance group
in annotation-local coordinates. Renderers translate the appearance by the origin of
`AnnotationInfo.rect` and skip annotations whose existing flag bits mark them
invisible, hidden or no-view. The text layer follows the same rule, while the PDF
writer emits the appearance into page content and the OFD writer emits the metadata
and appearance as an annotation file. Annotation actions are not represented in the
current IR.

## Optional Content Elements

`Element::OptionalContent` wraps content controlled by one or more PDF optional
content groups and records whether the content is visible under the default
configuration. Renderers and text extraction follow the children only when `visible` is
true; layout transforms apply to all children. The PDF reader preserves both visible and
hidden marked content (hidden content with `visible: false`). `FixedDocument` also carries
optional-content group metadata (default visibility and lock state) and alternate
configurations; the PDF writer emits them as default `/ON`/`/OFF` visibility, `/D /Locked`
and `/Configs` entries (including per-configuration `/Locked`) when supplied. Without group
default-visibility metadata the writer creates OCGs with an all-on configuration and writes
hidden elements under `/AllOff` membership dictionaries so default rendering keeps them hidden.
`/RBGroups`, `ListMode`, usage intents and automatic PDF metadata import are not represented.
Formats without optional content, including OFD, flatten visible children and skip hidden
children when writing.

## Transparency Groups

`Group` carries blend, isolation, knockout, soft-mask state and opacity. Renderers composite the
group as a unit and the text/layout layers traverse it as a group. The PDF writer emits
groups with non-normal blend modes, isolation, knockout, soft masks or opacity below 1 as
Form XObjects with `/Group` transparency attributes and ExtGState blend/mask resources;
group opacity is applied with the nonstroking alpha constant at the form invocation so
overlapping children composite as a unit. OFD has no equivalent group state, so its writer
distributes opacity to child alpha.

## Planned Layers

- `RenderPlan`: page-space commands and bounds (current); tile culling is implemented.
- `DevicePlan`: per-DPI/tile command visibility (current; CPU and tiny-skia consume it).
- `PageSnapshotCache`: LRU for parsed page snapshots (current).
- `DevicePlanCache`: multi-slot LRU for per-DPI/tile plans (current).
- `DevicePlan`: optional per-DPI/tile culling and precomputed device data.
- Backend caches: glyph outlines, atlases, decoded images and textures.

`DevicePlan` must not leak backend types into the public API.

## Migration Notes

- `PreparedScene`/`PreparedCommand`/`PreparedClip` remain aliases for
  `RenderPlan`/`RenderCommand`/`RenderClip`.
- `CpuRenderer` and `TinySkiaRenderer` expose both `render_prepared*` and
  `render_plan*` entry points during the transition.
- The wgpu backend consumes the same plan for path, text, image, mask, shadow,
  tiling, knockout and layered blend/compositing draws; nested clips remain
  device-space clip range lists evaluated by the GPU shaders.
