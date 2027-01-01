[English](README.md) | 简体中文

# ofdbox-folio

OFDBox Folio 是以“页”为中心的多格式文档引擎：读取 OFD、PDF、DOCX、PPTX，统一为 Flow IR / Composed IR / Fixed IR，并负责排版、渲染与写出。

## 特性

- 用同一个 Reader 打开 OFD/PDF/DOCX/PPTX：OFD/PDF 按需加载页面，DOCX 读入 Flow IR 后立即排版，PPTX 组版成幻灯片（解析版式、母版与主题）后立即排版。
- 将 Markdown 导入 Flow IR（标题、强调、链接、列表、代码块、表格与图片），并走同一套排版与 OFD/PDF 写出。
- 将受限 LaTeX 文档子集（文档类/纸张/字号选项、字体宏包/`fontspec` 字族选择、随文档类字号缩放的标题与各级标题字号、标准行内字号与字形声明、标准颜色命令与定义、表格行/单元格背景与基础 `tcolorbox`/`mdframed`/`framed` 盒子、sectsty 分级标题样式、`titleformat` 的样式部分、NFSS 字号/字族切换与近似小型大写、常用 `titlesec` 标题选项、带分隔线、分页标记、奇偶页槽位、H/F 区域过滤与首页样式的 `fancyhdr` 页眉页脚、文档类段落缩进与段间距及导言区 `\parindent`/`\parskip` 覆盖、`\noindent`、`geometry`/`fullpage` 边距、beamer 分帧分页、标题、段落、强调、常用文本符号与标志、常用重音/变音符号、常用行内盒子命令、紧接着段落文本开始的显示公式环境、支持标签选项的嵌套列表、局部 `multicols`/`multicols*` 分栏区域、引用、verbatim、支持列宽/表格线/`\multicolumn`/`\multirow` 与 `tabularx`/`longtable` 的表格、`calendar.sty` 七列日历环境、支持尺寸/路径/裁剪/页码选项的本地光栅与 PDF 图片、编号图注/表注/公式、子图与 `\captionof`、并排 `minipage` 行与 `wrapfigure`/`wraptable` 近似、`\label`/`\ref`/`\eqref`、脚注、标题页/目录、`\today`、简单 `\newcommand` 宏与递归 `\input`/`\include` 文件）导入 Flow IR。行内/行间公式以 `MathRun` 源码保存，由 RaTeX 数学排版子系统转换为矢量路径；无法解析的公式回退为源码文本并报告诊断。
- 用一套创建 API 构建 Flow IR：可直接写 DOCX，也可排版后从 Fixed IR 写 OFD/PDF/PPTX/位图。
- DOCX 写出保留原生列表编号、具名段落/字符样式与表格样式、分节起始方式与首页/奇偶页页眉页脚开关、表格样式 ID，并把局部栏区域写成连续分节；读取时把分节、样式与编号结构映射进 Flow IR。
- 支持把 Fixed IR 页面写回 PPTX：路径写为 DrawingML 自定义几何，文本写为可编辑文本框，图片作为媒体嵌入；不支持的组/图片状态以诊断降级。
- 以 Fixed IR 作为统一读取模型：按需加载、文本选择/搜索、页面缓存、增量渲染。
- 排版产出的 `FixedDocument` 可以包回 Reader（`FixedDocumentSource`），复用缓存、选择与搜索。
- 可用 `Document::load_fixed_document` / `DocumentSource::load_fixed_document` 把完整文档读入单个 `FixedDocument`，保留页面、元数据、附件、表单、签名、可选内容、输出意图、注解元数据和引用资源。
- 相同输入、相同字体字节、相同引擎版本，输出确定。
- CPU 渲染器 + 可选 GPU 后端；GPU 后端按构建时 `gpu27` / `gpu30` 特性二选一（wgpu 27 或 30）。
- OFD/PDF 写出支持字体子集化。

整个引擎围绕一条主流程组织：

```text
创建 API ───┐
            ├──► Flow IR ──────► DOCX 写出
DOCX 读取 ──┘        │
                     │ 排版（单向）
                     ▼
                Fixed IR ──────┬──► 位图渲染
                     ▲         ├──► OFD 写出
                     │         ├──► PDF 写出
                     │         └──► PPTX 写出
                     │
OFD / PDF 读取 ──────┘
```

Flow IR 是语义化、可编辑的流式模型（twip，无绝对坐标）；Fixed IR 是不可变、可缓存的页面模型（毫米，原点左上、y 向下）。排版是唯一向下路径；OFD/PDF 读取绕过排版，DOCX 写出直接消费 Flow IR，OFD/PDF/PPTX 写出消费 Fixed IR。

## 架构

```text
ofdbox-folio                门面：格式探测、Reader、创建 API、便捷转换
├─ ofdbox-folio-ofd        OFD 读写              → ofdbox-core
├─ ofdbox-folio-pdf        PDF 读写              → hayro-syntax（lopdf 可选）
├─ ofdbox-folio-docx       DOCX 读写             → zip + quick-xml
├─ ofdbox-folio-pptx       PPTX 读写             → zip + quick-xml
├─ ofdbox-folio-markdown   Markdown → Flow IR
├─ ofdbox-folio-latex      受限 LaTeX → Flow IR
├─ ofdbox-folio-math       RaTeX 数学排版 → Fixed IR 路径
├─ ofdbox-folio-layout     Flow → Fixed，单向排版
├─ ofdbox-folio-render     Fixed → 位图，CPU/GPU 渲染与缓存
└─ ofdbox-folio-ir         Flow IR、Fixed IR、几何、资源、文本层、Reader 契约
```

格式适配、排版与渲染都依赖 `ofdbox-folio-ir`；`ofdbox-folio-ir` 不依赖任何格式库或渲染后端。

细节：[架构](docs/architecture.zh-CN.md) · [门面 & Reader](crates/ofdbox-folio/README.zh-CN.md) · [IR](crates/ofdbox-folio-ir/README.zh-CN.md) · [排版](crates/ofdbox-folio-layout/README.zh-CN.md) · [LaTeX](crates/ofdbox-folio-latex/README.md) · [数学](crates/ofdbox-folio-math/README.md) · [OFD](crates/ofdbox-folio-ofd/README.zh-CN.md) · [PDF](crates/ofdbox-folio-pdf/README.zh-CN.md) · [DOCX](crates/ofdbox-folio-docx/README.zh-CN.md) · [渲染](crates/ofdbox-folio-render/README.zh-CN.md)。

## 快速开始

```bash
cargo test --workspace
```

读取页面（OFD、PDF、DOCX 使用同一套 API）：

```rust
use ofdbox_folio::{Document, OpenOptions};

let mut document = Document::open_path("input.ofd", OpenOptions::default())?;
let page = document.page(0)?;

// DOCX 会在打开时读入 Flow IR 并完成排版。
let mut document = Document::open_path("input.docx", OpenOptions::default())?;
```

构建 Flow IR 并写 DOCX，或排版后写 OFD：

```rust
use ofdbox_folio::{
    docx::{DocxWriteOptions, write_flow},
    ir::{Block, FlowDocument, Inline, ParaStyle, Paragraph, TextRun, TextStyle},
    layout::layout,
    ofd::{OfdWriteOptions, write_fixed},
};

let mut flow = FlowDocument::new(Default::default());
let mut paragraph = Paragraph::new(ParaStyle::default());
paragraph.runs.push(Inline::Text(TextRun::new("你好，世界", TextStyle::default())));
flow.push(Block::Paragraph(paragraph));

let docx = write_flow(&flow, &DocxWriteOptions::default())?;

let mut fonts = MyFontProvider::new();
let fixed = layout(&flow, &mut fonts)?;
let ofd = write_fixed(&fixed, &OfdWriteOptions::default())?;
```

命令行渲染或转换：

```bash
cargo run -p ofdbox-folio --example ofd_to_png -- input.ofd output.png 0 96
cargo run -p ofdbox-folio --example docx_to_ofd -- input.docx output.ofd
```

## 保证与限制

- 单向：只允许 Flow → Fixed；Fixed IR 不保留对 Flow 的反向引用。
- 格式中立：OFD/PDF/DOCX 类型不出现在 IR、排版或渲染接口中。
- 页面不可变：`Page` 可缓存、可跨线程共享；OFD/PDF 打开时不会构建全部页面（DOCX、PPTX 会立即排版）。
- 单位固定：Flow 用 twip，Fixed 用毫米，原点左上、y 向下。
- 确定性：不读时钟、随机数或环境变量；相同输入 + 字体 + 选项 + 版本 → 相同输出。
- 失败以错误或诊断返回；解析器面对不可信输入不 panic，并包含针对 OFD/PDF 固件与生成的 DOCX/PPTX 包的确定性变异冒烟测试。

已知限制：

- OFD 未内嵌字体时需要调用方提供 `FontProvider`；否则文本仍保留在文本层，但不绘制。
- OFD 模板页目前被展平进页面内容。
- 页面缓存只计算页面结构；字体和图片是文档级共享资源。
- GPU 后端覆盖实色填充、路径和文字的实色/渐变描边、路径和文字填充的线性/径向渐变、裁剪、atlas 文字和 RGBA 图片；混合模式回退到 CPU 绘制。
- OFD 的 Pattern/Mesh 填充尚未写出；PDF 的平铺 Pattern 和 JPEG2000 尚未读取。
- DOCX 在打开时立即排版，页数与排版耗时都在打开阶段支付；页面缓存缓存的是排版后的页面，而不是延迟解析。PPTX 同理，组版后立即排版。
- PPTX 写回把每个 Fixed IR 页面写成一个幻灯片：路径、文本与图片分别写为自定义几何、可编辑文本框和嵌入媒体（保留图片颜色效果列表，图片遮罩合成为 alpha PNG）；页面链接写为透明的超链接形状，外部 URI 使用外部链接关系、内部页面使用幻灯片跳转关系。组裁剪/遮罩/混合模式/隔离/挖空/阴影、注解、锚点链接、大纲和附件会被展平或省略并写入降级诊断；填充与描边以 sRGB 写出，渐变近似，所有页面使用第一页尺寸。设置 `PptxWriteOptions::unsupported_group_policy = Rasterize { dpi }` 后，含不支持的组状态的页面会改为嵌入 CPU 渲染的整页图片（含注解的页面除外）。PPTX 读取是对 PowerPoint 的近似：已实现集合之外的预设几何退化为外接矩形；除内置的 Medium Style 2 - Accent 1 外的表格样式以普通网格代替；图表支持柱状/条形、折线、散点和饼图（三维变体按平面绘制，圆环按饼图绘制，平滑曲线和虚线/点线分别按直线/实线绘制），气泡图、雷达图、面积图、股价图、曲面图和复合饼图只记诊断不绘制；SmartArt 使用其存储的绘图；OLE 对象使用预览图；WMF/EMF 图片通过原生 EMF+ 与纯 Rust 的 legacy GDI 回退绘制，并会把 EMF+ 缺口和回退记录计数写入诊断（EMF+ `DrawImage` / `DrawImagePoints` 绘制的压缩位图和内嵌 EMF 图元文件图片（位图源矩形按目标四边形裁剪）、EMF+ Replace/Intersect/Union/XOR/Exclude/Complement 裁剪路径与矩形（Union/XOR/Complement 按析取项各绘制一次并裁剪，重叠项可能重复叠加半透明颜色；同时应用 `OffsetClip`、页面缩放/单位与平移/缩放/旋转世界变换）、EMF+ 矩形、路径及布尔 Region 节点树填充（布尔区域按裁剪组合绘制，重叠项可能重复叠加半透明颜色）、饼形/扇形填充与弧线描边、闭合/开放基数样条曲线与 Bezier 曲线（含相对坐标点数组）、矩形、多边形、椭圆和路径填充上的全部 53 种 EMF+ hatch 样式、无 GetDC 回退且不带 brush 变换或设备空间标志的位图 Texture 画刷的 Tile/TileFlipX/TileFlipY/TileFlipXY 平铺，带布局对齐的 `DrawString` 文本框支持换行/NoWrap、版式矩形裁剪与对齐，已原生支持；EMF+ 画笔端点、连接、斜接限制、虚线样式、偏移和自定义虚线数组已应用；legacy GDI `ExtTextOutW` 在存在 Dx 字符步进数组时按精确字符步进绘制，并支持 `ETO_OPAQUE` 背景矩形与 `ETO_CLIPPED` 文本裁剪范围；`EMR_SMALLTEXTOUT` 支持 UTF-16 或 8-bit 小字符字符串以及可选 bounds；`EMR_POLYTEXTOUTA/W` 的 EmrText 数组复用同一文本输出逻辑；legacy `IntersectClipRect`、`ExcludeClipRect`、`OffsetClipRgn` 会在 save/restore 之间维护 DC 裁剪状态；`SelectClipPath` 支持 AND/DIFF/COPY，以及无现有裁剪时的 XOR（无现有裁剪时 OR 为 no-op；对已有裁剪做并集/XOR 会记为 skipped）；`ExtSelectClipRgn` 支持矩形区域数据的 COPY/AND/DIFF，以及无现有裁剪时的 OR/XOR；带变换或 Clamp 的 Texture 画刷、字符串截断、tracking、边距、RTL/竖排文字与高级字符串格式、复杂 hatch 图案仍有近似）；内阴影、发光、倒影、柔化边缘采用组合层近似（填充形状的发光使用零偏移模糊阴影、倒影使用四段裁剪渐隐、内阴影在偏移硬边新月之外增加四层裁剪内描边以近似模糊）；已知 Pattern 预设用裁剪后的平铺矢量几何绘制（密度/彩纸等图案有简化，未知预设或标记数超过上限时回退为混合纯色），文字倒影用四段镜像渐隐绘制，文字内阴影和柔边仍未绘制；音频/视频、动画、切换、备注和批注忽略。主题色（按 PowerPoint 自己的变换算法：tint/shade 在线性光下向白/黑混合，亮度与饱和度变换在 HSL 中计算）与主题字体、版式/母版的占位符定位与 `p:txStyles` 级联、主题背景填充（`p:bgRef`，其路径渐变遵循 PowerPoint 的平方距离色带）与图片背景均已解析；文字样式级联会逐级逐字段套用版式与母版占位符以及形状自身的 `a:lstStyle` 覆盖。字间距（`a:rPr@spc`）会参与排版；项目符号保留自身的字体、颜色与字号；图片的颜色效果（`a:duotone`、`a:lum`、`a:grayscl`、`a:biLevel`）会绘制；形状、图片与文字 run 的 `a:outerShdw` 外阴影由 CPU 渲染器绘制，wgpu 后端通过回退到 CPU 绘制（tiny-skia 后端暂不绘制）。真实样例可用 `scripts/pptx-compare.ps1` 与 PowerPoint 逐页对比。
- DOCX 排版只是近似 Word（不保证逐行一致）；表格、页眉页脚的保真度仍在打磨。DOCX 写出会恢复语义化列表编号（含标记字符格式、实例级 `w:lvlOverride` 结构与带图片关系的图片项目符号定义）、分节方式及页码格式/起始页、垂直对齐与行号、带条件底纹/段落格式的表格样式定义与带样式引用的具名段落/字符样式定义，但每个 numId 仍各自生成抽象编号定义，排版阶段仍把图片项目符号渲染为文本回退标记，原始“省略/显式设置”的样式覆盖与表格条件样式中的边框/字符属性仍会被压平，分节文本方向、双向文本、左右页边距镜像与文档网格属性尚未建模。

- LaTeX 只是受限文档适配器，不是 TeX 引擎：不加载宏包、不执行 TeX 编程结构、不解析引用/BibTeX，也不支持复杂浮动体。只展开带必选参数（及可选默认值）的 `\newcommand`/`\renewcommand` 宏；不支持的命令与环境通过 Flow IR 诊断报告。它识别常见标准文档类及部分别名、`geometry` 与 `fullpage` 的边距/纸张等选项、10/11/12pt、横向与单/双栏选项，并把 beamer 的 frame 转换为幻灯片；自定义类、完整宏包语义、beamer 主题/overlay 与页码引用尚未建模。支持 `multicols`/`multicols*` 作为按块流排的局部栏区域：最终页可平衡或顺序填充，栏间距取自 `geometry` 的 `columnsep`；`\columnbreak` 被忽略，块不会跨栏拆分，位于页面级分栏、表格单元格或其他框架内，含不支持内容，或包含高于单栏块的区域会回退为单栏并记录 Geometry 诊断。DOCX 写出器将局部栏区域写成连续分节；DOCX 读取器将其作为分节读出，而不是重建局部 `Block::Columns`。article/report 会生成默认的居中页码页脚；正文开始前的 `\pagestyle{plain|empty}` 可启用或关闭它。`fancyhdr` 样式支持左/中/右页眉页脚槽位、`\thepage`、页眉页脚分隔线、`E`/`O` 奇偶页限定符、`H`/`F` 区域过滤以及具名 `\fancypagestyle` 定义；`\markboth`/`\markright`/`\markleft` 的标记经多遍排版供 `\leftmark`/`\rightmark` 使用。奇偶页与首页页眉页脚集由这些限定符填充，正文开始前的 `\pagestyle`/`\thispagestyle` 可设置全局或首页样式；正文开始后的样式切换、独立具名 fancy 样式、无新标记页面的标记延续以及字段级字符样式属于近似或尚未支持；book 的标题页眉仍未建模。`\input`/`\include` 会相对当前文件递归读入，并受深度与总大小限制；文件名不展开宏，不处理 `\includeonly`，且 `\include` 不强制分页。章节、图表和公式会编号；通过 TeX `\begin` 的控制序列解析调用的章节命令（例如 `\begin{section}{Title}`）会按标题处理；`\label`/`\ref`/`\eqref` 支持向前引用，但多行对齐环境中的标签只绑定到最后一行编号。本地光栅图片支持 `width`、`height`、`scale`、`keepaspectratio`、`\graphicspath`、省略扩展名的探测、90 度倍数的 `angle` 以及 `trim`/`viewport` 裁剪；本地 PDF 图片会按页栅格化（`page=N`）。仍不支持 EPS/SVG 图片、任意角度旋转与完整的 graphicx 裁剪语义；失败的图片会留下 `[image unavailable: ...]` 占位文本。figure/table 的浮动位置选项会被忽略，浮动体按阅读顺序排版，但 `wrapfigure`/`wraptable` 会作为方形绕排浮动体锚定到后续段落；并排 `minipage` 在可容纳时会组成横向行，独立或过高的 `minipage` 回退为顺序流，且过高的行仍无法跨页拆分；支持子图与 `\captionof`；带显式宽度的子图会按行横向分组，间距为近似值，而不是纵向堆叠；普通 `tabular`/`longtable` 使用内容驱动的自然宽度，保留 `p`/`m`/`b` 固定列，并让跨列单元格撑宽可伸缩列；`tabular*`/`tabularx` 使用声明宽度。在自动宽度表格中，单列自然宽度的 `\multicolumn` 和 `\multirow` 的 `*` 宽度会把固定列转为内容宽度；被提升的列仍参与表格宽度拟合，同一列混用固定列与自然宽度单元格仍为近似。`\def\arraystretch`、`\tabcolsep` 与 `\leftskip` 等表格/段落设置会被读取并忽略，未应用到版面。导言区的 `\setcounter{secnumdepth}` 控制哪些标题层级显示编号，标题参数也可以跨行。Hyperref 的 `colorlinks` 会为外部 `\url`/`\href` 文本着色，`\hypersetup` 的 `pdfinfo` 或常见 `pdf...` 元数据键会写入标题、作者、主题、关键词、创建者和日期；链接边框、书签、`pdfusetitle`、producer 元数据及内部或引用链接颜色仍未建模。题注使用正体并按文档类缩放。`\multirow` 单元格在其跨过的行能完整容纳于当前页时垂直居中。嵌套表格、局部 `\cline` 表格线、完整的 `tabularx` 宽度分配细节与完整竖线布局仍为近似。`calendar.sty` 的 `calendar` 环境会通过 `\StartingDayNumber`、`\day`、`\BlankDay`、`\daysep` 与 `\finishCalendar` 映射为七列日历表格；其中 `\daysep` 用破折号近似，原宏包的 tabularx 双线表头与日期头 minipage 布局未精确复现。文本字体字族由常见字体宏包与 `fontspec` 字族命令映射，并为缺字声明拉丁回退字族，标题与各级标题字号与段落基线间距按文档类默认值处理；`titlesec` 的常见标题对齐、字族、字重与斜体选项会被应用；`sectsty` 的逐级 `\sectionfont` 风格声明以及 `\titleformat`/`\titleformat*` 的样式代码会被应用，标签、分隔符、大小写变换、`\titlespacing`、titlesec 字号/间距包选项以及真实小型大写字体仍未建模；标准 `article`/`report`/`book` 文档还会按 LaTeX 默认值处理段落缩进与段间距；导言区 `\setlength` 可覆盖 `\parindent`/`\parskip`，`\noindent` 会取消当前段首缩进且保留该行其余内容；标准行内字号切换（`\tiny` 到 `\Huge`）以及字族/字重/字形声明（`\rm`、`\sf`、`\tt`、`\bf`、`\md`、`\it`、`\sl`、`\up`、`\em`、`\normalfont`）会在所属花括号分组或段落内生效；`\fontsize`/`\selectfont` 设置字符大小，`\usefont` 近似映射常见字族/字重/字形代码，小型大写用小写字母转大写并缩放到 80% 字号近似。声明不会跨环境内的多个段落延续，行内字号切换与 `\fontsize` 不会重新计算段落基线间距。颜色支持覆盖 `\textcolor`、`\color`、导言区 `\definecolor`、常见基础颜色名及少量常见 SVG/dvips 名称、两段/三段 `!` 混色以及 `RGB`/`rgb`/`HTML`/`gray`/`cmyk` 模型；`\colorlet`、任意宏包颜色名集合、其他模型与字段颜色尚未建模。表格 `\rowcolor` 与行首 `\cellcolor` 会应用单元格底色；`tcolorbox`、`mdframed` 与 `framed` 环境会映射为带边框的方形块，并支持常见背景、标题和边框选项。行内盒子命令（`\makebox`、`\framebox`、`\raisebox`、`\parbox`、`\fbox`、`\colorbox`、`\fcolorbox`）会保留盒内文本，但忽略宽度、抬升基线、边框与背景色；页面背景色、圆角、渐变、阴影及完整的 `tcolorbox`/`mdframed` 选项集合尚未建模。`\parskip` 的可伸缩分量未建模。`\today` 在原生目标上展开为当前英文日期（UTC），本地化日期格式尚未建模。公式使用内置 KaTeX 字体集合，因此这些字体之外的字符（包括 CJK 回退字形）会被跳过。公式源码会保留，但 DOCX 只写出 `$...$`/`$$...$$` 文本并报告诊断，而不是原生 OMML；Markdown 写出源码形式；`\\` 后的可选垂直间距会被接受但忽略，非数学环境 `\end` 后同一行的尾部文本不会恢复；`\=`、`\>` 等制表位命令与 `\t` 连音重音尚未支持。文本样式声明拉丁回退字族（`Times New Roman`、`Arial`、`DejaVu Sans`、`DejaVu Serif`），主字体缺失的字形可由可用回退字体补齐；若所有可用字体都缺字，排版阶段仍会报告缺字警告。PDF、OFD 与 PPTX 通过排版得到矢量路径。

EMF/EMF+ 正确性优先的剩余工作计划见 [docs/emf-fidelity-plan.md](docs/emf-fidelity-plan.md)。

## 状态与路线图

| 阶段 | 内容 | 状态 |
|---|---|---|
| R1 Reader 内核 | IR、OFD 读取、CPU 渲染、文本层、页面缓存 | 已完成 |
| R2 Flow 文档 | Flow IR、排版（分栏/表格/页眉页脚/目录）、DOCX 读写、创建 API | 进行中 |
| R3 PDF 加固 | 字体/CMap、Pattern、透明度、加密、坏文件容忍 | 进行中 |
| R4 文档能力 | 注释/表单、附件、大纲编辑、GPU | 计划中 |

## 验证

```bash
cargo test --workspace
```

验收要点：生成的 OFD 可被严格读取，严格重写后字节一致；排版摘要在跨平台稳定；Reader 内存随总页数增长保持有界；选择/搜索不重复解析页面；单页损坏不影响其它页面。

## 文档与许可

- [架构](docs/architecture.zh-CN.md) · [门面 & Reader](crates/ofdbox-folio/README.zh-CN.md) · [IR](crates/ofdbox-folio-ir/README.zh-CN.md) · [排版](crates/ofdbox-folio-layout/README.zh-CN.md) · [LaTeX](crates/ofdbox-folio-latex/README.md) · [数学](crates/ofdbox-folio-math/README.md) · [OFD](crates/ofdbox-folio-ofd/README.zh-CN.md) · [PDF](crates/ofdbox-folio-pdf/README.zh-CN.md) · [DOCX](crates/ofdbox-folio-docx/README.zh-CN.md) · [渲染](crates/ofdbox-folio-render/README.zh-CN.md)
- English docs: [Architecture](docs/architecture.md) · [Facade & Reader](crates/ofdbox-folio/README.md) · [IR](crates/ofdbox-folio-ir/README.md) · [Layout](crates/ofdbox-folio-layout/README.md) · [LaTeX](crates/ofdbox-folio-latex/README.md) · [Math](crates/ofdbox-folio-math/README.md) · [OFD](crates/ofdbox-folio-ofd/README.md) · [PDF](crates/ofdbox-folio-pdf/README.md) · [DOCX](crates/ofdbox-folio-docx/README.md) · [Render](crates/ofdbox-folio-render/README.md)
- [English README](README.md)

本项目采用 MIT 或 Apache-2.0 双许可，可任选其一：[LICENSE-MIT](LICENSE-MIT) · [LICENSE-APACHE](LICENSE-APACHE)。数学依赖与内置 KaTeX 字体的许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
