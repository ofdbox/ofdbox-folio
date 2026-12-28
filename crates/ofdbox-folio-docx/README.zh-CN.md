[English](README.md) | 简体中文

# ofdbox-folio-docx

[`ofdbox-folio`](../../README.zh-CN.md) 的 DOCX 读写适配器：用 `read_flow()` 把 DOCX 包解析为 Flow IR，再用 `write_flow()` 把 Flow IR 写回 DOCX 包。

## Public Entry Points

- `read_flow()` 与 `read_flow_path()` 从 DOCX 字节或文件返回 `FlowDocument`；`DocxReadOptions` 限制单个解压后部件的字节数。
- `write_flow()` 返回 DOCX 字节，`write_flow_with_report()` 额外返回降级诊断，`write_flow_path()` 直接写入文件；三者都接收 `DocxWriteOptions`。
- `probe()` 判断字节是否为 DOCX（包含 `word/document.xml` 的 ZIP）；`DocxError` 是适配器错误类型。

本 crate 不接触 Fixed IR，也不做排版或渲染；DOCX 排版近似 Word，但不承诺逐行一致。

## Coverage

`ofdbox_folio::docx::write_flow()` 把 Flow IR 写成 DOCX 包（`[Content_Types].xml`、`document.xml`、`styles.xml`、`settings.xml`，需要时还有 `numbering.xml`、页眉页脚、`footnotes.xml`/`endnotes.xml`、`media/*`、`docProps`），覆盖分节与页面设置（含分栏、分节起始方式、首页与奇偶页页眉页脚开关）、段落与字符格式、原生列表编号（层级、起始值、缩进、重新编号规则与标记字符属性）、具名样式（含表格样式定义、look 标志与条件底纹/段落格式）、制表位与前导符、表格（含表格样式 ID）、行内与浮动图片、页眉页脚、`PAGE`/`NUMPAGES` 域、超链接、脚注尾注引用、自动目录域、书签与大纲级别。固定 ZIP 时间戳，相同输入产生相同字节；`write_flow_with_report()` 额外返回降级诊断。DOCX 读取由统一 Reader 分发（`read_flow` + 排版 + `FixedDocumentSource`）；见 [门面 & Reader](../ofdbox-folio/README.zh-CN.md)。

## Known Limitations

- 读取时样式按 OOXML 级联（文档默认 → 段落样式链 → 字符样式链 → 直接格式）逐字段解析，并以解析后的属性值导出到 Flow IR，同时段落和 run 保留样式 ID。写出时会重建具名段落/字符样式，包括 `based_on`、默认样式 ID 与段落样式携带的字符属性；原始“省略/显式设置”的覆盖以及 `next`/`link`/隐藏标志等未建模的样式元数据不会保留。
- 排版会应用具名段落样式的段落属性；具名段落样式携带的字符属性会为 DOCX 写回保留，而读取阶段已把这些字符属性压平进每个 run 的直接样式。
- 原生列表编号可往返层级格式、标记模板、起始值、缩进、重新编号规则与标记字符属性（`ListLevel.style`，覆盖字体、字号、粗斜体、颜色及其他 Flow 文本样式字段）；图片项目符号和原始 `w:lvlOverride` 结构会被压平。读取时仍会把渲染后的标记插入段落 run 供排版使用；写出时在生成原生编号前会去掉该前缀。
- 具名表格样式可往返边框、单元格内边距、对齐、宽度、表格 look 标志、单元格段落属性以及条件底纹/段落格式；条件样式中的边框/字符属性和其他未建模的表格样式元数据会被压平或省略。读取时表格单元格仍会收到压平后的条件格式。
- 分节起始方式、首页和奇偶页页眉页脚开关可以往返；垂直对齐、页码格式等更高级的分节属性尚未表示。
- 无法表达的浮动图片会降级为行内图片，合并单元格按普通单元格处理；两者都会在 `FlowDocument.report` 留下诊断，内容不会被静默丢弃。
- DOCX 排版近似 Word，不承诺逐行一致；表格与页眉页脚的一致性仍在加固。

## See Also

- [Architecture](../../docs/architecture.md) · [架构](../../docs/architecture.zh-CN.md)
- [Reader](../ofdbox-folio/README.md) · [Reader 中文](../ofdbox-folio/README.zh-CN.md) — 统一 Reader 如何经 `read_flow` 与排版分发 DOCX。
- [ofdbox-folio-ir](../ofdbox-folio-ir) — 本 crate 使用的 Flow IR、`FlowDocument` 与诊断契约。
- [ofdbox-folio-layout](../ofdbox-folio-layout) — 把本 crate 读出的 Flow IR 排成 Fixed IR 页面。
- [ofdbox-folio](../ofdbox-folio) — 把 `read_flow` + 排版 + `FixedDocumentSource` 串起来的门面。
