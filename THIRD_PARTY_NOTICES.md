# Third-party notices

OFDBox Folio is dual-licensed under MIT or Apache-2.0. The following third-party
components are used by the math subsystem and LaTeX image handling:

- **image** 0.25 is licensed under the MIT OR Apache-2.0 License. Source:
  <https://github.com/image-rs/image>. It decodes and re-encodes raster images
  when LaTeX `angle`, `trim` or `viewport` options require pixel transforms.

- **RaTeX** (`ratex-font`, `ratex-katex-fonts`, `ratex-layout`, `ratex-parser`,
  `ratex-types`, and their transitive RaTeX crates), version 0.1.16, is licensed
  under the MIT License. Source: <https://github.com/erweixin/RaTeX>.
- **KaTeX fonts** bundled by `ratex-katex-fonts` are licensed under the SIL Open
  Font License 1.1. Source: <https://github.com/KaTeX/KaTeX>. The font licence
  text and provenance notice ship inside the `ratex-katex-fonts` package
  (`fonts/OFL.txt` and `fonts/FONT_NOTICE.txt`).
