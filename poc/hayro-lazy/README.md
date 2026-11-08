# hayro lazy-loading PoC

Standalone experiment for evaluating [`hayro-syntax`](https://docs.rs/hayro-syntax/latest/hayro_syntax/)
(and `hayro-interpret` / `hayro`) as a lazy, read-only replacement for `lopdf` in
`ofdbox-folio-pdf`.

The crate has its own `[workspace]` on purpose: it is not part of the folio workspace and must
not affect CI/MSRV checks. Delete the whole directory once the experiment is finished.

## Run

```powershell
cd poc/hayro-lazy
cargo run --release -- <file.pdf> syntax "0,1,2,100,800,1600"
cargo run --release -- <file.pdf> mmap "0"
cargo run --release -- <file.pdf> lopdf "0,1,2,100,800,1600"
cargo run --release -- <file.pdf> render "0,100,800" out-dir
cargo run --release -- <directory> batch
```

Modes:

- `syntax`: read into `Vec`, open with `Pdf::new`, interpret selected pages into a counting
  `Device`.
- `mmap`: map the file and pass the mapping to `Pdf::new(Arc::new(mmap))`.
- `lopdf`: baseline — `lopdf::Document::load_mem`.
- `render`: rasterize selected pages with `hayro::render` and write PNGs.
- `batch`: open every PDF below a directory, report page counts vs lopdf, page-0 interpretation
  time and glyph/path/image counts.

## Results (Windows, release, `1658页 Java面试突击核心讲.pdf`, 131.6 MB, 1658 pages)

| Step | Working Set | Commit | Time |
|---|---:|---:|---:|
| read file into `Vec` | 130.2 MB | 126.4 MB | - |
| `hayro-syntax` open (Vec) | 138.7 MB (+8.5 MB) | 134.8 MB | **7.1 ms** |
| interpret 6 sampled pages | 151.9 MB (+13 MB) | 149.1 MB | 1–11 ms/page |
| drop document | 17.2 MB | 13.8 MB | - |
| `hayro-syntax` open (**mmap**) | **14.2 MB** | 9.3 MB | **7.3 ms** |
| first page content stream via mmap | 14.6 MB | 9.6 MB | 0.3 ms |
| `lopdf` open (Vec) | **413.2 MB peak** | 415.3 MB | 89.3 ms |

Interpretation of the sampled pages produced 1–26 paths, 74–1157 glyph runs and no images;
the first page includes one-time font setup cost.

`hayro::render` at 1× took 9–18 ms/page and produced the expected page content
(PNG output is intentionally outside the repository).

## Batch compatibility (212 PDFs from `../pdf_export`)

```
hayro_ok=212  hayro_fail=0  page_count_mismatch=0
```

Every PDF opened, page counts matched lopdf, and page 0 interpreted without errors. This only
proves syntax-level compatibility for this corpus; visual output and text extraction still need
a dedicated comparison before replacing lopdf.

## What this proves / does not prove

Proven:

- The 282 MB lopdf object model can be replaced by ~8.5 MB of hayro metadata (or ~0 MB of
  committed memory with mmap) for a 131 MB, 1658-page PDF.
- Opening is ~12× faster and per-page interpretation is in the same range as lopdf page parsing.
- `hayro-interpret` exposes a `Device` API (`draw_path`, `draw_glyph_run`, `draw_image`,
  clip/transparency groups) that can be bridged to the folio IR while keeping the existing
  vector/GPU rendering path.

Not proven yet:

- Text selection/search extraction from `GlyphRun` (needs Unicode mapping / ToUnicode).
- Annotations, forms, outlines, attachments.
- Encrypted PDFs (hayro 0.9 exposes `Pdf::new_with_password`, but coverage must be tested).
- Visual equivalence across the full PDF corpus.
- MSRV: hayro 0.9 declares Rust 1.92; the folio workspace currently declares 1.89.
