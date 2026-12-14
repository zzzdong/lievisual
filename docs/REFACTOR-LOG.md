# lievisual 重构日志

> 记录本次重构（`docs/refactor-lievisual.md` 的落地）的变更点、临时调整，以及与初始计划的差异。
> 每次重构会话追加一节；条目按时间倒序排列（最新在上）。

---

## 会话 6（2026-12-14）：补齐 roadmap §5（栅格设置 / 逐图元混合 / clip 零拷贝）

### 背景

会话 5 只做了"对照 vello 无状态 API 的预案"，把三项能力缺口记进 roadmap §5。本次把三项实现。

### 变更点

| 文件 | 变更 |
|------|------|
| `src/scene.rs` | `FillStrokeStyle` 新增 `blend: Option<BlendMode>` + `with_blend()` / `effective_blend()`；`Clip::to_bezpath_into(&mut BezPath)`（`to_bezpath()` 改为其包装） |
| `src/render/svg.rs` | 逐图元混合：`begin_blend` / `end_blend` 把该图元包进 `<g style="mix-blend-mode:…">`（Porter-Duff 退化不包裹） |
| `src/render/vello_pixmap.rs` | 逐笔 `set_blend_mode` + 绘制后复位；`RenderQuality` 枚举与 `with_threads` / `with_quality` / `with_hint_cache`；`render_with(RasterizerSettings)`；`clip_scratch` 复用缓冲；`flush()`（multithreading 模式必需） |
| `Cargo.toml` | features `multithreading`（`vello_cpu/multithreading`）、`raster-quality`（`vello_cpu/f32_pipeline`）；版本号未单独提升（并入未发布的 0.4.0） |
| `docs/*` | roadmap §5 标记完成、api-overview / design / README 补新入口、迁移文档标注状态 |

### 设计取舍

- **逐图元混合 vs 节点级混合**：节点级是隔离合成（子树先合成再混，对应 `<g style="mix-blend-mode">`）；
  逐图元是每笔与背景混合（`FillStrokeStyle::blend`）。两者语义边界写进字段文档：描边居中压在填充上
  会被混两次；要"整块图形先合成再混"应使用节点级属性。
- **vello 类型不外泄**：`with_threads(u16)` / `with_quality(RenderQuality)` / `with_hint_cache(usize)`
  都是自有的中性类型；`RenderMode` / `Level` 不进入公开 API。`Level`（SIMD 档位）暂不暴露，
  等有需求再包一层自有枚举。
- **`Quality` 缺 feature 时优雅退化**：`cfg!(feature = "raster-quality")` 判断，未开启则走
  `OptimizeSpeed` 而不是 panic。
- **`with_hint_cache` 会重建 `Resources`**：文档要求首次渲染前调用（构建器链式用法天然满足）。
- **clip 缓冲复用带来的额外收获**：`to_bezpath_into` 顺带暴露给下游（复用缓冲），`to_bezpath`
  保持原签名，不破坏现有调用。

### 验证

- `cargo test`：310 单测 + 8 doctest 全绿（默认 feature）；`--features multithreading,raster-quality`
  亦全绿（此前 `multithreading` 下会因缺 `flush()` panic，已修）。
- 新增回归：栅格端"混合后复位、不污染后续图元"、SVG 端"只包裹该图元且 `<g>` 配平 / Porter-Duff
  退化"、设置项默认档位逐字节不变、`Quality` 缺 feature 可渲染、`to_bezpath_into` 复用缓冲清空旧内容、
  手绘 pass 拆分图元后保留逐图元混合。
- `clippy --all-targets`（两种 feature 组合）与 `cargo doc` 零告警。
- 注意：`--all-features` 需要 `extra-image-codecs` 的 `image`/`color_quant` 依赖，离线环境未缓存，
  该组合未在此验证。

### 环境注记

验证过程中 `/` 分区写满（target 6.1G），`cargo clean` 后重新构建完成验证；`rm` 被编辑器
shim 成"移入回收站"，磁盘满时无法删除文件，需用 `cargo clean` 之类的方式释放空间。

---

## 会话 5（2026-12-14）：后端契约改为无状态（并入未发布的 0.4.0）

### 背景

vello 正在把 `vello_cpu` / `vello` 的 API 改成无状态（[PR #2121](https://github.com/linebender/vello/pull/2121)：paint /
transform / stroke 作为每次 `fill/stroke_path` 的参数，而不是 context 上的 setter），
理由是「隐式全局状态让每个调用方都不得不防御性地重述所有状态，且漏设置/漏恢复会静默出错」。
lievisual 的 `Renderer` 正是同一模型（9 对 `push_*/pop_*` + 后端镜像栈），因此按同一方向改造。

### 变更点

| 文件 | 变更 |
|------|------|
| `src/render/mod.rs` | 新增 `DrawCtx`（transform / color_matrix / antialias，`Copy`，提供 `with_node` / `affine` / `paint_color`）与 `Composite`（clip / opacity / blend / mask / filter / name + `is_identity`）；trait 改为「绘制调用带 ctx」+ 唯一一对 `push_composite` / `pop_composite`；遍历改名为 `render_scene_with_ctx` / `render_content`（其余 `*_with_ctx` 化） |
| `src/scene.rs` | `NodeScope::composite()`：IR 侧作用域 → 后端侧 `Composite`；文档说明为何不再压栈 |
| `src/render/svg.rs` | 变换改为逐图元 `transform="matrix(…)"` 属性（下标 `<g transform>` 消失）；clipPath / mask / sweep 楔形组各自带同一份变换；删除 `color_matrices` / `antialias_stack` 字段；`<g>` 只由 `push_composite` 产生 |
| `src/render/vello_pixmap.rs` | `set_ctx` 每次绘制前把 `ctx` 重新声明到（仍有状态的）vello_cpu 上；删除 `transform_stack` / `color_matrices` / `antialias_stack`；抽出 `begin_frame` / `canvas_request`；`render_frame` 把 base 变换作为 `DrawCtx` 传入遍历 |
| `src/lib.rs`、`docs/*` | 契约说明、模块表、CHANGELOG 同步 |

### 设计取舍

- **只值化「每绘制状态」**：paint / transform / 颜色矩阵 / 抗锯齿进 `DrawCtx`；
  **合成作用域**（clip / filter / opacity / blend / mask）本质仍是 begin/end（vello 也保留
  `push_layer`），因此收敛为**一对** `push_composite` / `pop_composite`，而不是硬塞进参数。
- `Composite` 与 `NodeScope` 的分工写进类型：`NodeScope` 是 IR 的完整节点属性，`composite()`
  去掉已折进 `DrawCtx` 的三项——两边不会再对「这是局部还是累积」产生歧义。
- `pop_composite` 接收同一份 `Composite`（像旧的 `pop_scope`），后端不需要自己记「弹几次」。
- SVG 端不再用 `<g transform>` 包裹：变换是图元的属性，output 更平，且不可能出现
  「包裹组的变换与元素自身的变换不一致」。

### 验证

- `cargo test`：304 单测 + 8 doctest 全绿。新增契约回归：
  `draw_ctx_composes_transform_child_first`、`node_transform_is_emitted_on_the_element`、
  `composite_scopes_are_balanced`、`text_transform_merges_rotation_with_node_transform`。
- 既有跨后端锁依旧通过：`region_equal_to_the_full_canvas_is_bit_identical`、
  `gradient_stays_in_user_space_under_node_transform`、`region_respects_clip_and_opacity`、
  多行文本分带、图片 object-fit/平铺、sketch 排线裁剪等 → 改造没有改变渲染结果。
- `cargo clippy --all-targets` 零告警；`cargo doc --no-deps` 零告警；`cargo run --example demo`
  正常输出 demo.svg / demo.png。

### 待跟进（0.6 方向）

- 升到无状态版 `vello_cpu` 后，删掉 `set_ctx` 的「重新声明」（变换 / 别名直接作为参数传）。
- 别名阈值届时只有 context 级：`SceneNode::antialias` 在栅格端需要降级为「整场景一个值」或忽略
  （SVG 端仍可逐 shape `shape-rendering`）。
- mask 若上游改成显式化，可去掉 `build_mask` 的整幅位图。

---

## 会话 4（2026-12-14）：全项目审查后的缺陷修复与硬化（目标版本 0.4.0，未发布）

### 背景

对全部源码 + 设计文档做了一次架构/实现审查（289 测试、clippy 干净），发现两类问题：
**静默的跨后端不一致**（多行文本、fit 与图层变换的复合顺序、`font_index`）与**架构上会
静默降级的地方**（`Renderer` 作用域方法的空默认实现、双真值源、双套锚点实现）。
参考 `../weaveui/src/{scene,render,text}`（把早期 lievisual 源码集成后改造的版本）落地。

### 变更点

| 文件 | 变更 |
|------|------|
| `src/render/vello_pixmap.rs` | `draw_text` 逐行叠加 `TextLine::bounds.min_y()`；字体按 blob id 缓存 `peniko::FontData`（不再每帧 `to_vec` 整份字体）；`FontData::new(.., run.font_index)`；新增 `resize()` 与 0 尺寸回退到场景尺寸 |
| `src/render/raster.rs` | **新增**：纯像素搬运（预乘转换、vello 位图 ↔ RGBA8、可分离重采样）+ 单测 |
| `src/render/mod.rs` | `draw_image` / `push_*` / `pop_*`（除 name）改为**必需方法**，无默认实现 |
| `src/render/svg.rs` | 位图 → `data:` URI 缓存；`escape_text` 剔除 XML 1.0 非法控制字符 |
| `src/text/layout.rs` | `TextRun::font_data`: `Arc<Vec<u8>>` → `parley::fontique::Blob<u8>` |
| `src/text/engine.rs` | 删除 `FONT_BYTE_CACHE`（Blob 自带共享）；`compute_text_offset` 委托 `TextBaseline::anchor_offset` |
| `src/fit.rs` | 图层变换与 fit 的复合顺序修正为 `fit.then(&t)` |
| `src/geometry.rs` | `Transform::then` 文档修正（实际是 rhs 先、self 后）+ doctest |
| `src/pixmap.rs` | 新增 `try_to_png()`；`to_png()` 变成它的 `expect` 包装 |
| `src/scene.rs` | 新增 `Element::refresh_layout()`；`Element::Text` 文档写明 spans/layout 双真值源的约束 |

### 与 weaveui 的对照

- **直接照搬**：`Blob<u8>` 字体数据、渲染器侧 `font_cache`、逐行 `line.bounds.min_y()` 平移、
  作用域方法必需化、图片缩放/预乘工具从后端文件里拆出。
- **weaveui 没有、本次额外修**：`font_index` 仍传 0（weaveui 亦如此）、`fit_scene` 的图层复合
  顺序、SVG 控制字符、`compute_text_offset` 双实现、`Renderer` 之外的双真值源（改为
  `refresh_layout` 的安全出口）。
- **未跟进**：`Element::Text` 的 `color` 分离（weaveui 为了让排版缓存与颜色解耦加的字段）——
  lievisual 没有测量缓存，加了会扩大 IR 面；`TextRun::split_at` 返回偏移对的签名（防御性改进，
  当前调用点无漂移）。

### 验证

- `cargo test`：301 单测 + 8 doctest 全绿（新增多行文本、fit+图层、0 尺寸、`resize`、
  XML 控制字符、重采样、图片 URI 复用等回归）。
- `cargo clippy --all-targets`：零告警；`cargo doc --no-deps`：零 rustdoc 告警。

### 遗留（未做）

- `scene.rs`（约 2.9k 行）与 `svg.rs`（约 2.9k 行）仍可继续拆分（IR / 样式 / 颜色矩阵 /
  混合模式映射）。
- SVG 坐标统一 `{:.2}` 精度与 kurbo `to_svg()` 的全精度不一致（大坐标下亚像素级误差）。

---

## 会话 3（2026-08-18）：Image 集成重构——pixmap 化、不做解码、依赖 feature gate

### 背景与计划

按讨论的四点规划重做图片集成：
1. **自有 pixmap**：`SceneImage` 改持已解码 RGBA8 位图（自有类型，与后端解耦）。
2. **lievisual 不做解码**：移除 `image::load_from_memory` 解码路径。
3. **引入 `png` 库做 PNG 编解码**（常驻）。
4. **feature gate 引入 `image`** 做额外编解码（默认不启用）。

### 变更点

| 文件 | 变更 |
|------|------|
| `Cargo.toml` | 新增常驻 `png = "0.18"`；`image` 改 `optional` + 新 feature `extra-image-codecs = ["dep:image"]`（默认关闭） |
| `src/pixmap.rs` | **新增**自包含 RGBA8 位图类型 `Pixmap`（见下） |
| `src/scene.rs` | `SceneImage` 从"编码字节"改持 `pixmap: Pixmap`；新增 `from_pixmap` / `from_rgba8` / `from_png`；删除 `data`/`format`/`mime()`；`from_encoded` 置于 feature 内 |
| `src/lib.rs` | 注册 `pixmap` 模块；re-export `Pixmap` |
| `src/render/vello_pixmap.rs` | `draw_image` 移除解码，直接消费 `image.pixmap`；新增 `resize_rgba8` 双线性缩放替代 `image::resize_exact`；`pixmap_to_png` 改用 `png` crate 编码 |
| `src/render/svg.rs` | `draw_image` 从 base64 原始字节改为 `pixmap.to_png()` → `data:image/png` |
| `src/render/mod.rs` | `Renderer::draw_image` 文档更新（不再解码） |

### `Pixmap` 设计（`src/pixmap.rs`）

- 自有类型：`width` / `height` / `pixels: Arc<[u8]>`（RGBA8 紧排，`stride = 4*width`）。
- 构造：`from_rgba8(width, height, pixels)`（长度校验）、`decode_png`。
- 编码：`to_png()`（RGBA8 → PNG，供 SVG 内嵌 / `render_png`）。
- 解耦：不依赖 vello/SVG，各后端按需消费。
- 解码约定：lievisual 只做 PNG 解码（`png` 库）；jpeg/webp/gif 等经 `image`（feature）。

### `SceneImage` API 变化

- 删除：`data` / `format` / `mime()`（编码字节与格式标签概念移除）。
- 新增：`from_pixmap(Pixmap)`、`from_rgba8(w,h,Arc<[u8]>)`、`from_png(&[u8])`、`width()` / `height()`。
- 保留：`object_fit` / `with_object_fit` / `preserve_aspect_ratio` / `Element::image`。
- feature 内：`from_encoded(&[u8])`（jpeg/webp/gif 解码）。

### 验证

- `cargo build`（默认 + `--features extra-image-codecs`）均通过。
- `cargo clippy`：无新增告警。
- `cargo test`：96 passed / 1 failed（唯一失败仍是既有 `condensed_font_width_is_narrower`，与本次无关）。
- 新增测试：`Pixmap` 的构造校验 / PNG 往返 / 解码拒绝垃圾；`SceneImage` 的尺寸校验 / from_png 往返 / object-fit 映射 / 元素构造；SVG 图片 data-uri 断言更新。

### 临时调整 / 与计划不符处

1. **`png` 版本未显式对齐**：`png 0.18.1` 已在依赖树（`image` 传递引入），直接锁定 `png = "0.18"` 复用同一版本，避免重复。
2. **SVG 内嵌改为重编码**：由于 pixmap 化后 `SceneImage` 不再持有原始编码字节，SVG 只能把 RGBA8 重编码为 PNG 再内嵌。对 PNG 源无损；对 JPEG 源（feature 开启时）为"有损→无损"，格式统一为 PNG。**记录为预期行为差异**。
3. **`resize_rgba8` 自实现**：移除 `image` 解码依赖后，vello 的 object-fit 缩放需自实现。用双线性插值替代 `image::resize_exact(Triangle)`，够图表场景用；若需更高质量可后续换用其它缩放库。
4. **`image` 仅用于 decode 的 feature**：`extra-image-codecs` 仅暴露 `SceneImage::from_encoded`。PNG 编码走 `png` 库，`image` 不再承担编码职责。
5. **测试 base64 断言放宽**：SVG 图片测试原断言 `data:image/png;base64,AQID`（假字节），现改为断言 `data:image/png;base64,` 前缀 + 尺寸，因真实 PNG 编码字节不可预写。

### 下一步（未做，属后续会话）

- 计划 Step 4：liepress 接入（文本层切换、移除 parley 直依赖）——由用户独立进行。
- 计划 Step 5：GPU 后端、`Scene::bounds()` 等长期项。

---

## 会话 1（2026-08-18）：`TextRun` 收口 + `GlyphOutline`

### 背景与计划

按 `docs/refactor-lievisual.md` 落地顺序的第 1、2 步：

1. **Step 1 `TextRun` 收口**：补 `font_index`、`font_data` 统一为 `Arc<Vec<u8>>`、移除 parley 公共依赖。
2. **Step 2 `GlyphOutline`**：glyph id → `BezPath`，服务 PDF/DOCX 矢量字形。

### 变更点

| 文件 | 变更 |
|------|------|
| `Cargo.toml` | 新增依赖 `skrifa = "0.44"`（与依赖树中 parley 同源的版本对齐） |
| `src/lib.rs` | 注册 `pub mod glyph;` |
| `src/text.rs` | `TextRun` 新增 `font_index: u32` 字段；提取层 `extract_lines_from_parley` 从 `run.font().index` 捕获集合索引并透传到 `TextRun` |
| `src/glyph.rs` | **新增**字形轮廓模块（见下） |

### Step 1 细节（`src/text.rs`）

- `TextRun` 新增公开字段：
  ```rust
  /// 字体在字体文件集合（ttc / otc）中的索引。单字体文件恒为 0。
  pub font_index: u32,
  ```
- `extract_lines_from_parley` 内部 `run_infos` 元组从
  `(Color, Arc<Vec<u8>>, f32, parley::layout::Run, f32)` 扩为
  `(Color, Arc<Vec<u8>>, u32, f32, parley::layout::Run, f32)`（插入 `font_index`）。
- 捕获点：`let font = run.font(); let font_index = font.index;`（`font.index` 即
  ttc 集合索引，liepress `pdf.rs` 经 `run.font_data.index` 消费的正是同一字段）。
- 消费方 `vello_pixmap.rs` 读 `run.font_data`（不变），无需改动。

### Step 2 细节（`src/glyph.rs`，新增）

- 公开 API：`GlyphOutline::outline(font_data: &[u8], font_index: u32, glyph_id: u32, font_size: f32) -> Option<BezPath>`。
- 内部实现（skrifa）：
  1. `FontRef::from_index(&data, index)` —— 同时支持单字体文件与 ttc/otc 集合，索引越界返回 `None`；
  2. `font.outline_glyphs().get(glyph_id)` —— 取回 `OutlineGlyph`；
  3. `outline.draw(DrawSettings::unhinted(Size::new(font_size), LocationRef::default()), &mut pen)` ——
     以 ppem 缩放、无变量坐标；
  4. 自定义 `BezPathPen` 实现 skrifa `OutlinePen`，把 move/line/quad/curve/close 收集为 `kurbo::BezPath`。
- 坐标约定：输出 **y-down**（与 lievisual 其余几何 / Canvas 一致）；字形原点在基线；已按 `font_size` 缩放。
- 纯函数、无内部状态；未做轮廓缓存（见"与计划不符"）。
- 测试：`outline_extracts_glyph_path`（sans-serif 的 'A' 有非空矢量轮廓 + 非零包围盒）、
  `outline_handles_invalid_input`（坏字节 / 越界集合索引返回 `None`）。

### 验证

- `cargo build` 通过。
- `cargo test`：**85 passed / 1 failed**。新增 2 个 glyph 测试通过；唯一失败为
  `text::tests::decoration::condensed_font_width_is_narrower`。
- **该失败经 `git stash` 验证为既有问题**（原始代码同样失败，与本次改动无关），故不计为回归。
- `cargo clippy` 对新增代码无告警。

### 临时调整 / 与计划不符处

1. **`PathStyle` 不可用（计划偏离）**：初始想显式 `DrawSettings::with_path_style(PathStyle::FreeType)`，
   但 skrifa 0.44 的 `PathStyle` 在 `outline` 模块内是**私有**的（`use pen::PathStyle`，未 `pub use`），
   无法从外部 import。实际 `DrawSettings::unhinted` 默认即 `PathStyle::FreeType`，故移除显式设置、
   去掉 `PathStyle` 导入即可。**文档/API 均不受影响**。
2. **`LocationRef` / `Size` 仅经 `skrifa::prelude` 导出**：二者不在 skrifa crate 根，
   必须从 `skrifa::prelude` 导入；`FontRef` / `GlyphId` 在根。已据此调整 import。
3. **`bounding_box()` 需显式导入 `kurbo::Shape` trait**：测试中断言轮廓包围盒时，
   `BezPath::bounding_box()` 由 `Shape` trait 提供，测试内补 `use kurbo::Shape;`。
4. **轮廓缓存延后**：计划文档第 6 节未提缓存；当前实现"每次调用重建轮廓集合"，
   未做跨字形缓存。设计上保留"纯函数"语义，由消费方（如 liepress）按需做轮廓缓存。
   若后续字形吞吐成为瓶颈，再引入进程级缓存（类似 `text.rs` 的 `FONT_BYTE_CACHE`）。

### 下一步（未做，属后续会话）

- 计划 Step 4：liepress 接入（文本层切换、移除 parley 直依赖）——由用户独立进行。
- 计划 Step 5：GPU 后端、`Scene::bounds()` 等长期项。

---

## 会话 2（2026-08-18）：Builder 层（Canvas 风格便捷构造器）

### 背景与计划

完成 `docs/refactor-lievisual.md` 落地顺序的 **Step 3**：提供 Canvas 风格便捷构造层
（builder），在底层声明式 IR 之上加糖衣，产出 [`Element`]，不破坏 IR 与后端分离。

### 变更点

| 文件 | 变更 |
|------|------|
| `src/lib.rs` | 注册 `pub mod builder;` |
| `src/builder.rs` | **新增** Canvas 风格构造层（见下） |

### 设计

`Ctx`（不可变、可链式 `with_*` 派生）持有 Canvas 风格默认状态：
- `fill: Option<Color>`（`fillStyle`，仅作用于**形状**填充）
- `stroke: Option<Stroke>`（`strokeStyle` + `lineWidth`）
- `font: TextStyle`（`font` + `textAlign` + `textBaseline`）

方法均为纯函数返回 [`Element`]，可经 `From<Element>` 自动转 `SceneNode` 后 `scene.push(...)`：

| 方法 | Canvas 对应 | 说明 |
|------|------------|------|
| `fill_text(x, y, text)` | `fillText` | `(x,y)` 为锚点；对齐/基线由 `font.align`/`font.baseline` 决定 |
| `measure_text(text)` | `measureText` | 返回 `Size` |
| `fill_rect / stroke_rect` | `fillRect/strokeRect` | `(x,y)` 左上角 + `w/h` |
| `fill_circle / fill_ellipse` | `arc`+fill / `ellipse`+fill | 圆心/半径/半轴 |
| `line / polyline / polygon` | `moveTo/lineTo/…` | |
| `path(path, closed)` | `beginPath`+fill | 透传 `BezPath` + closed |

**文本锚点关键点**：渲染端（vello/SVG）**内部**已按 `style.align`/`style.baseline`
计算偏移（`vello_pixmap.rs:417-427` 的 `dx`/`dy`），所以 builder 的 `fill_text` 无需
手动算偏移，`(x,y)` 直接作为锚点即可——与 Canvas `fillText` 语义天然一致。

测试：7 个（锚点/颜色/矩形/形状/路径/测量/push 集成）。

### 验证

- `cargo build`、`cargo test`（92 passed / 1 failed）、`cargo clippy` 均通过。
- 唯一失败仍为**既有** `condensed_font_width_is_narrower`，与本次无关。
- builder 文档测试（doctest）通过。

### 临时调整 / 与计划不符处

1. **文本色与形状填充解耦（设计澄清）**：Canvas 里 `fillStyle` 同时决定形状与文本颜色；
   但 lievisual 把文本色并入 `TextStyle.color`。初始实现让 `fill` 优先覆盖文本色，导致
   `with_text_color` 被默认 `fill` 覆盖而"失效"。改为：**文本色 = `font.color`**（`with_text_color`
   写入该字段），**形状填充 = `fill`**。两者解耦，`with_fill` 不意外覆盖文本。已在模块文档与
   字段注释中说明这一与 Canvas 的差异。
2. **未实现 `strokeText`**：Canvas 有 `strokeText`（描边字形轮廓），但 lievisual 的
   `Element::Text` 仅支持字形填充，无字形描边。为避免误导性 API，builder 暂不提供
   `stroke_text`（记录为"暂不支持"，后续若需字形描边再扩展 IR）。
3. **`fill_stroke` 初稿冗余**：初始用 `self.fill.map(FillStrokeStyle::fill).and_then(|s| s.fill)`
   提取填充色，逻辑冗余；改为直接 `self.fill.map(Fill::Solid)`，并新增 `shape_fill()`
   （`fill` 回退到 `font.color`）统一形状填充色。
4. **未加 `setTransform`/`rotate` 等变换糖衣**：Canvas 的 `ctx.translate/rotate/scale` 在
   lievisual 中是 `SceneNode::with_transform`（节点级）。builder 层暂不包装变换，避免重复；
   用户可直接 `SceneNode::new(el).with_transform(...)`。记录为后续可选增强。

### 下一步（未做，属后续会话）

- 计划 Step 4：liepress 接入（文本层切换、移除 parley 直依赖）——由用户独立进行。
- 计划 Step 5：GPU 后端、`Scene::bounds()` 等长期项。
