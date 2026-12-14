# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] — 2026-12-14

首个把**后端契约**改为无状态的版本，同时修掉一批跨后端不一致缺陷、补齐栅格后端能力。

### 一、无状态后端契约（Breaking）

**Breaking**: the backend contract is now **stateless**, following the direction of vello's
["stateless API"](https://github.com/linebender/vello/pull/2121) and tiny-skia. An implicit
render context forced every backend to mirror the state it needed (transform stack, colour-matrix
stack, aliasing stack) and made "forgot to set X" / "forgot to restore X" a whole class of bug —
including the two cross-backend mismatches fixed in 0.4.0. State is now a value handed to each
call.

#### Changed (breaking)

- **`Renderer` has no drawing state.** Every `draw_*` method takes an extra
  `ctx: &DrawCtx` carrying the already-composed `transform` / `color_matrix` / `antialias`
  (see below). Nothing is set on the backend beforehand.
- **The nine `push_*/pop_*` pairs are gone** (`push_transform`, `push_opacity`, `push_blend`,
  `push_mask`, `push_filter`, `push_clip`, `push_color_matrix`, `push_antialias`, `push_name`).
  Compositing is a single pair: `push_composite(&Composite, &DrawCtx)` /
  `pop_composite(&Composite, &DrawCtx)`; per-draw state never needs a scope.
- **Traversal renamed and re-shaped**: `render_scene` → `render_scene_with_ctx(scene, ctx)` +
  `render_children(nodes, ctx)` / `render_layer(layer, ctx)` / `render_node(node, ctx)` /
  `render_content(node, ctx)` / `draw_element(element, ctx)`. `render_scene_ordered` is gone
  (its job is `render_scene_with_ctx`, which also accepts the base transform).
- Custom backends must now implement `draw_image` + `push_composite` / `pop_composite`
  explicitly; the geometry `draw_*` methods keep their `BezPath`-based default implementations
  (now with a `ctx` parameter).

#### Added

- **`render::DrawCtx`** — `{ transform, color_matrix, antialias }`, all absolutely composed.
  Convenience builders: `DrawCtx::IDENTITY`, `with_node`, `with_transform`, `with_color_matrix`,
  `with_antialias`, `affine()`, `paint_color()`. `Copy`, so passing it down the tree is free.
- **`render::Composite`** — the compositing half of a node scope: `{ clip, opacity, blend_mode,
  mask, filter, name }` plus `is_identity()`. Built from the IR with `NodeScope::composite()`,
  so `SceneNode` / `Layer` keep exactly one description of their attributes.
- `VelloPixmapRenderer::begin_frame` (reset + background + base transform) and
  `canvas_request` are now explicit helpers; `render_scene` reuses them, so
  `Scene::render(&mut raster_renderer)` produces a correctly set-up frame too.

#### Fixed / simplified

- The raster backend no longer keeps `transform_stack` / `color_matrices` / `antialias_stack`;
  the SVG backend no longer keeps a colour-matrix or aliasing stack, and no longer emits
  `<g transform>` wrappers — each shape carries its own accumulated `transform="matrix(…)"`
  (`clipPath` / `mask` content is transformed with the same matrix, so geometry and clip stay in
  one space, including the sweep-gradient wedge overlay).
- Text drawing no longer derives its base transform from a stack: `draw_text` composes
  `ctx.affine() ∘ text_transform` and adds `TextLine::bounds.min_y()` per line, which
  structurally removes the multi-line class of bug.
- Colour-matrix baking is now a single expression (`ctx.paint_color(c)`) shared by both backends;
  `push_color_matrix`'s stack reversal is gone.

#### Docs

- `design-lievisual.md` gains principle 1b ("stateless backend contract") and documents the
  split: `transform` / `color_matrix` / `antialias` → `DrawCtx`, the rest → `Composite`.
- `api-overview.md`, `lib.rs` and both backend module docs updated; `scene::NodeScope` documents
  why it is *not* pushed as a stack any more.
- New regression tests lock the contract: `DrawCtx` child-first composition, "transform is an
  attribute, not a `<g>`", balanced composite groups, and text merging rotation with the node
  transform into one attribute.

### 二、栅格设置透传 / 逐图元混合 / clip 零拷贝

对照 vello 的无状态 API 改造（#2144 / #2121）补齐三项能力缺口。详见
`docs/roadmap-lievisual.md` §5 与 `docs/vello-stateless-migration.md`。

#### Added

- **逐图元混合（per-shape blend）**：`FillStrokeStyle::blend: Option<BlendMode>` +
  `with_blend(..)` / `effective_blend()`。
  - SVG：把该图元包进 `<g style="mix-blend-mode:…">`（对单个元素应用 CSS 混合）；
  - 栅格：绘制前设置画笔混合模式、绘制后复位（`vello_cpu` 0.6 起该值随 `Paint` 传入，届时可删掉复位）。
  - 与节点级 `blend_mode`（隔离合成，整棵子树先合成再混）语义不同，字段文档已写明边界：
    描边居中压在填充上时逐笔混合会把描边再混一次；Porter-Duff 算子仅栅格端支持。
- **栅格调优入口**（`VelloPixmapRenderer`）：`with_threads(n)`、`with_quality(RenderQuality)`、
  `with_hint_cache(n)`；新增 cargo feature `multithreading`（`vello_cpu/multithreading`）与
  `raster-quality`（`vello_cpu/f32_pipeline`）。`RenderQuality::Quality` 在未开启
  `raster-quality` 时**优雅退化为** `Speed`，不会 panic。
- `Clip::to_bezpath_into(&mut BezPath)`：写入调用方缓冲，供栅格端复用 `clip_scratch`，
  消除「每个复合作用域分配一个 `BezPath`」。

#### Changed (breaking)

- `FillStrokeStyle` 新增 `blend` 字段 ⇒ 使用结构体字面量构造它的下游代码需补 `blend: None`
  （或改用 `FillStrokeStyle::fill/..::stroke` + `with_blend(..)`）。`Default` 语义不变。

#### Fixed

- 开启 `multithreading` feature 后光栅化会 panic（上游要求 rasterize 前 `flush()`）：`render_frame`
  与 `build_mask` 现在都先 `flush()`（单线程为 no-op）。

#### Verified

- 310 单测 + 8 doctest 全绿（默认 feature 与 `multithreading,raster-quality` 两种组合均通过）。
  新增回归：逐图元混合在栅格端"混合后复位、不污染后续图元"、
  SVG 端"只包裹该图元且 `<g>` 配平 / Porter-Duff 退化不包裹"、`with_quality/with_threads/
  with_hint_cache` 在默认档位下逐字节不变、`Quality` 缺 feature 时可渲染、`to_bezpath_into`
  复用缓冲会清空旧内容、手绘 pass 拆分图元后保留逐图元混合。

### 三、审查修复与硬化

Correctness + hardening release, driven by a full architecture/code review. Two silent
cross-backend bugs are fixed, the text pipeline no longer copies fonts, and the `Renderer`
trait can no longer silently drop content.

#### Fixed

- **Multi-line text overlapped on the raster backend.** Glyph coordinates are *line-relative*
  (the line's own offset lives only in `TextLine::bounds`), but `VelloPixmapRenderer::draw_text`
  never added it, so every line was drawn on the first line's baseline — a wrapped paragraph
  collapsed into one band of ink while the SVG backend (`<tspan dy>`) split it correctly. Each
  line now gets its own transform. Added a raster regression test (3 lines → 3 ink bands).
- **`fit_scene` composed the fit *inside* a layer's own transform.** `t.then(&fit)` puts the
  layer transform on the outside, so as soon as the two do not commute (a layer `translate`
  combined with a fit `scale`) the content landed off-canvas. The fit is now applied after the
  layer transform (`fit.then(&t)`), matching the default-layer group wrapper.
- **`font_index` was dropped on the raster path**: every glyph run was drawn with
  `FontData::new(.., 0)`, so a `ttc` / `otc` collection used the wrong face. The run's actual
  index is passed through.
- **SVG output could be invalid XML**: control characters that XML 1.0 forbids (C0 controls
  other than tab / LF / CR, U+FFFE / U+FFFF) were emitted verbatim and made the whole document
  unparseable. They are replaced with U+FFFD.
- `VelloPixmapRenderer::new(0, 0)` now falls back to the scene size, like
  `SvgRenderer::new(0.0, 0.0)`, instead of silently producing a 1×1 bitmap.

#### Changed

- **`TextRun::font_data` is a `parley::fontique::Blob<u8>`** (internally `Arc`-shared) instead
  of `Arc<Vec<u8>>`. Callers that need the bytes use `blob.data()` / `&*blob`. The raster
  backend caches `peniko::FontData` per blob id, so a font is neither copied per run nor
  re-parsed per frame (previously every `draw_text` deep-copied the whole font file).
- **`Renderer` scope / content methods no longer have empty default implementations**
  (`draw_image`, `push_transform`, `push_opacity`, `push_blend`, `push_mask`, `push_filter`,
  `push_clip`, `push_color_matrix`, `push_antialias` and their `pop_*`). A backend that forgets
  one now fails to compile instead of silently dropping opacity / clip / blend / filters /
  images. `push_name` / `pop_name` keep the empty default.
- **`compute_text_offset` is now a single definition**: its vertical component delegates to
  `TextBaseline::anchor_offset`, the same function both backends and `fit::scene_bounds` use.
  `Middle` / `Bottom` therefore shift slightly (they used cap bounds / logical bounds before,
  diverging from what was actually drawn).
- `Transform::then` documentation corrected: it applies **`rhs` first, then `self`**
  (`self · rhs`), i.e. Canvas ordering when called as `cur.then(&next)`. Note that
  `ColorMatrix::then` composes the other way round. Added a doc test.

#### Added

- `VelloPixmapRenderer::resize(width, height)` — change the canvas while keeping the font /
  glyph-atlas caches (previously a resize required a new renderer).
- `Pixmap::try_to_png()` — non-panicking PNG encoding (`to_png` remains the panicking
  convenience).
- `Element::refresh_layout()` — re-typesets `Element::Text` after its public `spans` / `style`
  fields were mutated, so the raster (layout-driven) and SVG (`spans`-driven) paths cannot
  silently diverge.
- `render::raster` module: the pure pixel helpers (premultiply / unpremultiply, vello bitmap ↔
  RGBA8, separable resampling) moved out of the rasterization backend and are covered by unit
  tests.
- `SvgRenderer` caches the PNG `data:` URI per bitmap, so an image reused by many elements (or
  as a tiled fill) is encoded once instead of once per element.

#### Upgraded

- `parley` 0.14, `vello_cpu` 0.5 (kurbo 0.13 / peniko 0.6 unchanged). `CHANGELOG` and the design
  document now state the versions that the manifest actually pins.

### 下一步（0.5.0 计划）

把 `src/render/vello_pixmap.rs` 适配层切换到 `vello_cpu` 的**无状态接口**
（`fill_path(path, fill, paint, transform, mask)` / `push_layer(Layer, transform)` /
`Paint::with_transform` / `RenderSettings::aliasing_threshold`），之后再发布 0.5.0。
迁移清单、逐行映射与风险（渐变坐标随形状变换、逐节点 AA 降级为整帧、`flush` 要求）见
`docs/vello-stateless-migration.md`，代码中对应 7 处 `NOTE(vello-0.6)` 标记。

## [0.3.3] — 2026-11-18

Patch release: refresh the text-layout and CPU-raster backends to the latest published `parley`
and `vello_cpu`. No public API changes.

### Changed

- Upgraded `parley` 0.12 → 0.13 and `vello_cpu` 0.3 → 0.4 (both keep `kurbo` 0.13 / `peniko` 0.6,
  so the direct `kurbo` dependency and public geometry types are unaffected).
- Parley 0.13 renamed `Layout::align` to `set_alignment` and applies it during line breaking;
  text layout now sets paragraph alignment **before** `break_all_lines` to preserve rendering.

## [0.3.2] — 2026-11-06

Minor release: incremental (region) rasterization for the vello_cpu backend, so a caller that
owns a persistent full-frame buffer can refresh a damaged rectangle instead of redrawing the
whole window.

### Added

- **`VelloPixmapRenderer::render_scene_region(scene, viewport, origin, width, height) -> Pixmap`.**
  Rasterizes only the requested device-pixel region and returns that region's bitmap
  (`width × height`, non-premultiplied RGBA8, same format as `render_scene_to_pixmap`), ready to
  be blitted at `origin` with a straight copy.
  - `viewport` is the **full** canvas size and is used only to compute the
    `preserveAspectRatio="xMidYMid meet"` fit; passing the region size here would rescale the
    scene instead of cropping it.
  - `origin` is applied as the *last* transform step (`translate(-origin) * scale * fit`), so it
    never influences scaling. It should be integer-aligned; a fractional origin shifts the scene
    by a subpixel amount and shows up as anti-aliasing seams along the region border.
  - The scene background is filled across the whole region, which makes an overwrite blit correct
    for opaque backgrounds.
  - `RenderContext` / `Resources` are reused as before, so glyph and atlas caches persist across
    region renders.

### Changed

- `render_scene_to_pixmap` now delegates to a private `render_frame` that both entry points
  share. Its behavior is **bit-identical** to 0.3.1 (`viewport` = canvas size, `origin` = 0);
  all existing tests keep passing unchanged.

### Tests

- `render::vello_pixmap::tests::region_equal_to_the_full_canvas_is_bit_identical`
- `render::vello_pixmap::tests::region_matches_the_same_area_of_the_full_canvas`
  (allows ≤1 LSB per channel: area-AA coverage quantisation depends on canvas tiling, so a
  region render can differ from the same area of a full-canvas render by one unit on AA edges)
- `render::vello_pixmap::tests::region_paints_the_scene_background_across_the_whole_region`
- `render::vello_pixmap::tests::region_respects_clip_and_opacity`

### Docs

- README dependency snippet updated from `0.2` to `0.3` (it was stale since the 0.3.0 release).

## [0.3.1] — 2026-10-16

Patch release: cross-backend consistency fix for rotated text on the raster backend, plus a
regression test and a minimal repro example.

### Fixed

- **Rotated text on the raster (PNG) backend now rotates the whole run, matching SVG.**
  `VelloPixmapRenderer::draw_text` passed the text block transform (rotation around the anchor +
  `align` / `baseline` anchor offset) to glifo's `glyph_transform` — a **per-glyph** transform
  applied *after* glyph positioning (its documented use is skew for fake italics; glyph positions
  only receive the run transform's linear part). Every character therefore rotated around its own
  laid-out position while inter-character positions stayed unrotated — the "single character
  rotation" artifact — whereas the SVG backend's `<text transform="rotate(...)">` rotates the
  whole block. The block transform is now applied as the **glyph run's scene transform**
  (`ctx.set_transform`, composed with the parent transform on the same stack `push_transform`
  uses, restored by `pop_transform` afterwards); the misused `glyph_transform` call is removed.
  The inline background rectangle is still drawn before the push (its corners are pre-transformed,
  so pushing first would double-apply).
  Regression test: `render::vello_pixmap::tests::text_rotation_rotates_whole_run`;
  cross-backend repro: `examples/rot_text.rs`.

## [0.3.0] — 2026-10-13

Breaking release aligned with `vello_cpu` 0.3 / `parley` 0.12: scene-tree containers, the full
compositing stack (`BlendMode` incl. Porter-Duff / `Mask` / `Filter` / `ColorMatrix`), sweep
(conic) gradients, image fills, per-corner rounding and path operations. Downstream can now depend
on lievisual alone for rasterization and text layout — no direct `vello_cpu` / `parley` dependency.

### Added

- **First-class container / traversal API on the scene tree** (pure refactor, no behaviour change):
  - `SceneNode::{is_group, children, children_mut}` — inspect a `Group` container without matching
    `Element::Group` directly.
  - `SceneNode::{visit, visit_mut}` — pre-order traversal of a node and its whole subtree.
  - `Scene::{visit_nodes, visit_nodes_mut}` — document-order traversal over the default node list
    and all layers.
  - `Scene::{root_lists, root_lists_mut}` — the scene's top-level node lists (the default list plus
    each visible layer with its `transform`), shared by bounds / effects / rendering.
  - `Renderer::render_children` — the single recursion used by the default list, layers and groups.
  Internally this collapses the ad-hoc `match Element::Group` in the sketch / fit / render passes
  onto the shared accessors.
- **`BlendMode`** (CSS `mix-blend-mode` / W3C Compositing Level 1) as a first-class compositing
  attribute:
  - `SceneNode::blend_mode` + `SceneNode::with_blend_mode`, and `Layer::blend_mode` +
    `Layer::with_blend_mode`; `builder::Ctx::with_blend` applies it to every produced node.
  - `Renderer::push_blend` / `pop_blend` (default no-op, so backends without blend support degrade
    to `Normal`). The default node/layer scope pushes blend **outside** opacity, so a scope is first
    scaled by opacity and then blended with the backdrop.
  - vello maps to `peniko::BlendMode`; SVG emits `<g style="mix-blend-mode:…">`.
- **`Mask`** — an alpha mask applied to a node's subtree at **compositing** time (not a
  per-primitive clip), so non-binary masks work (a translucent solid or a gradient gives a smooth
  fade): `Mask { shape: Clip, fill: Fill }` (`Mask::new` / `with_fill`), `SceneNode::mask` +
  `SceneNode::with_mask`, `builder::Ctx::with_mask`, and `Renderer::push_mask` / `pop_mask`
  (default no-op). The mask is the **outermost** compositing scope. vello rasterizes it into a
  canvas-sized `vello_cpu::Mask` and uses `push_layer(mask)`; SVG emits
  `<mask maskContentUnits="userSpaceOnUse">` + `mask="url(#…)"`.
- **`Filter`** — a post-processing filter applied to a node's subtree (rendered offscreen,
  filtered, then composited): `Filter::blur(std_dev)` and
  `Filter::drop_shadow(dx, dy, std_dev, color)`; `SceneNode::filter` + `SceneNode::with_filter`,
  `builder::Ctx::with_filter`, and `Renderer::push_filter` / `pop_filter` (default no-op). Scope
  order is `clip → filter → opacity → blend → mask` (mirrors CSS `filter` → opacity →
  `mix-blend-mode`). vello maps to `filter_effects::{FilterFunction::Blur,
  FilterPrimitive::DropShadow}`; SVG emits `<filter>` with `feGaussianBlur` / `feDropShadow`.
  Note: vello's filter support is single-primitive and panics under multi-threaded rendering
  (which lievisual does not enable).
- **Porter-Duff compositing ops** on `BlendMode` — `Clear`, `Copy`, `Dest`, `DestOver`, `SrcIn`,
  `DestIn`, `SrcOut`, `DestOut`, `SrcAtop`, `DestAtop`, `Xor`, `Plus`, `PlusLighter` — mapped to
  peniko's `Compose` (with the identity mix). `BlendMode::is_porter_duff()` distinguishes them.
  They are **raster-only**: SVG (and the browser) expose no per-element equivalent, so the SVG
  backend degrades them to `Normal` (rendered without a `mix-blend-mode` group).
- **Sweep (conic) gradients** — `SweepGradient` / `Fill::SweepGradient`, the natural fit for
  gauges, progress rings and pie sectors: the **angle** around a centre drives the ramp.
  `SweepGradient::new(center, start_angle, end_angle, stops)` (radians, y-down, clockwise — the
  same convention as `Element::Arc` / `Element::Pie`) and `SweepGradient::full(center, start, stops)`
  for a whole turn; a partial range expresses a progress arc. Exact on the raster backend
  (`peniko::GradientKind::Sweep`). SVG has no conic paint, so the SVG backend **approximates** it by
  using the shape itself as a `<clipPath>` and painting `SWEEP_WEDGES` (120) solid wedges sampled
  from the ramp (a whole turn is painted; `spread` decides what the angles outside the range look
  like). Inside `<mask>` content a sweep degrades to the colour at the middle of its ramp.
- **Gradient spread** — `GradientSpread::{Pad, Repeat, Reflect}` (SVG `spreadMethod`) on
  `LinearGradient` / `RadialGradient` via `with_spread`, mapped to peniko `Extend` (raster) and
  `spreadMethod` (SVG; `Pad` is the default, so it stays implicit and the common output is
  byte-identical). New constructors `LinearGradient::new(start, end, stops)` /
  `RadialGradient::new(center, radius, stops)`.
- `scene::sample_stops` (ramp sampling: clamp outside, linear interpolation inside),
  `SweepGradient::ramp_t` / `SweepGradient::sample` — the shared sampling used by the SVG wedge
  approximation.
- **`ColorMatrix`** (colour filters — grayscale / tint / colour-matrix, the usual chart-theming
  tool) as a node attribute: `SceneNode::color_matrix` + `SceneNode::with_color_matrix`, carried by
  `NodeScope` and applied through `Renderer::push_color_matrix` / `pop_color_matrix` (default
  no-op). Presets: `IDENTITY`, `grayscale()`, `saturate()`, `hue_rotate()`, `brightness()`,
  `contrast()`, `tint()`, plus `from_rows()` / `values()` / `then()` (composition) / `apply()`.
  Nested matrices compose down the tree (a child's matrix applies to the raw colours, its
  ancestors' afterwards).
  **How it is applied:** there is no colour-matrix primitive in `vello_cpu` / `peniko`, and vello
  does not expose a subtree's offscreen bitmap, so lievisual **bakes the matrix into every paint
  colour it emits** (solid fills / strokes / text, every gradient stop, sketch pen colours) — on
  **both** backends, so they agree pixel for pixel, at zero render cost. Two documented
  consequences of baking rather than post-processing: **images are not affected**, and scope
  machinery is not content (the scene background, a mask's paint and a `Filter`'s own drop-shadow
  colour are not colour-filtered).

- **Per-corner rounded rectangles** — `CornerRadii` (`uniform(radius)` / `new(tl, tr, br, bl)` /
  `From<f64>`), carried by `Element::RoundedRect { radii }` and produced by
  `Element::rounded_rect(rect, radius, style)` (a plain `f64` still works) and
  `builder::Ctx::round_rect_radii`. `Renderer::draw_rounded_rect_radii` is the new entry point; a
  **uniform** radius keeps going through SVG's native `<rect rx="…">` (so existing output is
  byte-identical) while a per-corner shape degrades to a path. The sketch pass honours all four
  radii (kurbo clamps each to half the shorter side).
- **Per-node anti-aliasing** — `SceneNode::antialias: Option<bool>` + `with_antialias`, resolved
  down the tree (`None` inherits; the root is anti-aliased) through
  `Renderer::push_antialias` / `pop_antialias`. `Some(false)` gives crisp, hard edges: SVG emits
  `shape-rendering="crispEdges"` on each shape, vello sets its aliasing threshold to `Some(0)`
  (and the threshold is reset at the start of every frame, since `ctx.reset()` does not document
  restoring it). Text is unaffected (SVG has a separate `text-rendering`).
- **Image resampling quality** — `ImageQuality::{Nearest, Bilinear, Bicubic}` on
  `SceneImage.quality` (+ `with_quality`). The raster backend now implements a **separable**
  resampler: `Nearest` samples the closest pixel (blocky — exact for pixel art), `Bilinear` uses a
  triangle kernel, `Bicubic` Catmull-Rom (a = -0.5). When *minifying*, the kernel is widened in
  proportion to the scale so it acts as a prefilter — the previous fixed 2-tap bilinear downscale
  aliased badly. Interpolation stays in premultiplied space (no dark halos). SVG can only hint the
  browser: `image-rendering="pixelated"` / omitted (default) / `"high-quality"`.
- **`ObjectFit::Tile`** — repeat an image at its **original pixel size** across the frame (clipped
  to it): the raster backend wraps while blitting, SVG emits a `<pattern>` plus a rect covering the
  frame.
- **`Fill::Image(ImageFill)`** — an image used as a **paint** (pattern fill): `ImageFill { image,
  tile }` repeats the bitmap on a `tile`-sized (user space) grid, with
  `ImageFill::natural(pixmap, at)` for the natural-size case. Both backends express it natively and
  identically (SVG `<pattern>`; peniko image brush in `Repeat` mode with a paint transform). Like
  `Element::Image`, an image fill is **exempt from `ColorMatrix`**.
- **Path operations** (`path`): the new `PathOps` trait adds boolean combinations (`boolean` with
  `BoolOp`, plus `union` / `intersect` / `difference` / `xor`), self-union clean-up (`normalize`),
  **stroke-to-path** (`outline`, curve-preserving), arc-length measurement (`path_length` /
  `point_at_length` → `PathSample` with a unit tangent / `trim`) and morphological **offset /
  inset**. Everything is **build-time and IR-neutral** — a `BezPath` in, a `BezPath` out — so the SVG
  and the raster backend render the result identically, with no per-backend work. Convenience entry
  points: `builder::Ctx::boolean_path` and `builder::Ctx::outline_path`.
  - Boolean ops go through **`i_overlay`** (new dependency; pure Rust, no `unsafe`, no threading by
    default) because kurbo 0.13 dropped `BooleanOps`. Curves are flattened at `tolerance`
    (`DEFAULT_TOLERANCE = 0.1`), so **the result is polygonal**; filling uses the **non-zero** rule —
    the default of both backends — so holes (opposite-wound contours) render as holes everywhere.
  - `offset` / `inset` are dilation / erosion by a disk (Minkowski), built from stroke-to-path plus a
    boolean op: they round convex (resp. concave) corners and treat the path as a **filled region**.
  - `Stroke::to_kurbo()` is now public — the single definition of a stroke style, shared by the
    raster backend and `PathOps::outline` (it used to be duplicated inside `VelloPixmapRenderer`).

### Changed

- **BREAKING:** `SceneImage` gained a `quality` field and `Fill` gained an `Image` variant, so
  struct literals / exhaustive `Fill` matches need updating (`SceneImage::from_pixmap` /
  `from_rgba8` / `from_png` and node constructors are unaffected). No downstream change was needed.
- **BREAKING:** `Element::RoundedRect`'s `radius: f64` became `radii: CornerRadii`, and
  `SceneNode` gained an `antialias` field — struct literals / patterns need updating
  (`Element::rounded_rect(rect, 3.0, style)` and the node constructors are unaffected).
  Downstream adaptations: `liecharts` 2 sites, `liemermaid` / `liepress` none.
- **BREAKING:** `LinearGradient` / `RadialGradient` gained a `spread` field, so struct literals no
  longer compile — construct with `LinearGradient::new(...)` / `RadialGradient::new(...)` (then
  `.with_spread(...)`). `Fill` gained a `SweepGradient` variant, so exhaustive matches need a new
  arm. Downstream adaptations: `liecharts` 1 literal, `liemermaid` 1 literal.
- **BREAKING:** `SceneNode` gained a `color_matrix` field (struct literals no longer compile — use
  `SceneNode::new(...)` / `SceneNode::group(...)` + `with_color_matrix(...)`). No downstream change
  was needed this time (all three consumers already build nodes through the constructors).


- **BREAKING — container vs. drawing content is now modelled by `NodeKind`.** `SceneNode.element`
  became `SceneNode.kind`: `NodeKind::Draw(Element)` (a drawable leaf) or
  `NodeKind::Group(Vec<SceneNode>)` (a container). `Element::Group` has been **removed** — `Element`
  is now purely "geometry + style" and no longer references `SceneNode`, so future container
  semantics (isolated layers, clip groups, …) extend `NodeKind` instead of polluting `Element`.
  Migration:
  - construct with `SceneNode::new(element)` / `SceneNode::group(children)` (unchanged signatures);
  - read a leaf via `SceneNode::element()` / `element_mut()` (or `into_element()` to take it by
    value) instead of matching `node.element` directly;
  - containers are still reached through `is_group()` / `children()` / `children_mut()` / `visit` /
    `visit_mut`, so traversal code needs no change;
  - replace `Element::Group { children }` matches with `children()` / `is_group()`.
  `Renderer::draw_element(element)` is the new single place that knows every `Element` variant.
  Downstream adaptations: `liemermaid` (1 construction site), `liecharts` (17 `.element` matches),
  `liepress` (1 struct literal, now `SceneNode::new(...).with_z(...)`).
- **`Layer` and `SceneNode` now share one compositing scope.** New `NodeScope` (transform / clip /
  filter / opacity / blend / mask / name) with `SceneNode::scope()` and `Layer::scope()`, plus
  `Renderer::push_scope` / `pop_scope` as the single implementation — `render_layer` no longer
  duplicates the push / pop sequence. Non-breaking: `Layer` semantics are unchanged (a layer is a
  named root group, so it still carries no clip / filter / mask).
- `SceneNode::z_index` is documented as **sibling-local ordering only** — it never reorders across a
  container boundary, and the default `Scene::nodes` list always draws below the named `Layer`s
  regardless of value. Regression test: `z_index_does_not_cross_root_lists`.
- **`VelloPixmapRenderer::render_scene_to_pixmap` now returns [`crate::Pixmap`]** (lievisual's own
  non-premultiplied RGBA8 bitmap) instead of `vello_cpu::Pixmap`. This removes the last public API
  that leaked a `vello_cpu` type, so downstream no longer needs `vello_cpu` in its dependency tree.
  `render_png` is unchanged (`-> Vec<u8>`).
- Text metrics migrated to parley 0.12: `LineMetrics` drops the `ascent` / `descent` fields (now the
  methods `ascent()` / `descent()`) and gains `block_min` / `block_max` / `content_block_min` /
  `content_block_max` / `cap_height` / `x_height`. `TextLayout` / `TextLine` drop the per-glyph
  `ink_bounds` field and `TextLayout::ink_bounds()`; use the font-level boxes `layout_bounds` /
  `line_box_bounds` / `logical_bounds` / `cap_bounds` instead.
- `parley` re-export bumped to 0.12.

### Removed

- **`GlyphOutline` / the `skrifa` dependency.** The glyph-outline extractor
  (`GlyphOutline::outline` / `GlyphOutline::ink_box`, glyph id → `kurbo::BezPath`) and its direct
  `skrifa` dependency have been removed; no backend or internal caller used it, and the visual text
  box is now derived from font-level metrics (`TextLine::logical_bounds` / `cap_bounds`). This is a
  **breaking** change for downstream code that imported `GlyphOutline` (e.g. for PDF/DOCX vector
  glyphs).

### Fixed

- **Node / layer opacity is now isolated compositing.** The vello backend previously multiplied the
  opacity into each primitive's color alpha, so a `Group`/`Layer` with **overlapping** sub-shapes
  composited differently from the SVG backend's `<g opacity="…">` (overlaps came out darker). Opacity
  is now applied as a `vello_cpu` layer (`RenderContext::push_layer`), i.e. to the *composited
  result* of the scope — matching SVG and fixing the cross-backend inconsistency (roadmap P0-1).
  Regression test: `render::vello_pixmap::tests::group_opacity_is_isolated`.
- **SVG masks were luminance masks.** The emitted `<mask>` now carries `mask-type="alpha"`: SVG
  defaults to *luminance*, so an opaque black mask hid everything on SVG while showing fully on the
  raster backend (alpha = 255) — contradicting the `scene::Mask` contract (the paint's *alpha* is
  the mask value).
- **Partial sweep gradients had a seam mismatch between backends.** The SVG wedge approximation
  sampled wedge colours by the unwrapped angle, painting the whole `[end_angle, start_angle)` gap
  with the end colour; the raster backend evaluates per pixel at the angle mod 2π, so the band just
  below `start_angle` takes the **start** colour (`Pad`) / mirrored colours (`Reflect`). Wedges are
  now sampled at the wrapped angle too — agreement for every spread, not just full turns starting
  at 0. Regression tests: `sweep_partial_wrapped_wedges_take_start_color` (SVG) /
  `sweep_partial_pad_clamps_wrapped_region_to_start_color` (raster).
- **Gradient stops interpolated in premultiplied alpha on the raster backend.** SVG `<stop>`
  interpolates straight (non-premultiplied), so semi-transparent stops showed a slight colour
  difference between backends; the raster side now uses
  `peniko::InterpolationAlphaSpace::Unpremultiplied`, matching SVG and `scene::sample_stops`.

## [0.2.0-beta.2] — 2026-08-31

Second pre-release of 0.2.0: **dual licensing** and a rewritten English README. No code changes.

### Changed

- **Dual-licensed under MIT OR Apache-2.0** (previously Apache-2.0 only). The Apache text lives in
  `LICENSE-APACHE` (copyright placeholder filled in), MIT in `LICENSE-MIT`; `Cargo.toml` now
  declares `license = "MIT OR Apache-2.0"`.
- README rewritten in English and slimmed down (~163 → ~110 lines).

## [0.2.0-beta.1] — 2026-08-31

首个 0.2 预发布，供下游（liemermaid / liepress / liecharts）实机验证破坏性变更。
验证通过后内容原样转为 0.2.0 正式版。

A pre-release of 0.2.0, focused on **cross-backend consistency** (SVG and raster must agree),
**text correctness**, and a much larger **Canvas-like construction API**.

### Added

- **`fit` module** — content-bounds and canvas-fitting helpers that previously had to be
  re-implemented downstream:
  - `element_bounds` / `node_bounds` / `nodes_bounds` / `scene_bounds`
  - `FitOptions` + `fit_scene(&mut Scene, opts)`
  - Bounds account for stroke half-width, node/layer transforms, text rotation and
    `baseline_shift`; `visible = false` subtrees are skipped; elliptical arcs use exact extrema
    instead of the full-ellipse box.
- **`Path2D`** — a mutable path accumulator mirroring Canvas's `beginPath` … `fill()` workflow:
  `move_to` / `line_to` / `hline_to` / `vline_to` / `quad_to` / `curve_to` / `arc` / `arc_ccw` /
  `ellipse` / `rect` / `round_rect` / `circle` / `add_path` / `close_path`.
  Arcs are approximated with at most one cubic Bézier per 90°.
- **`Ctx` gains the rest of the Canvas vocabulary plus lievisual's superset**:
  - Path terminators: `fill(&path)` / `stroke(&path)` / `fill_stroke_path(&path)`
  - Node attributes: `with_transform` / `translate` / `rotate` / `scale` / `with_alpha` /
    `with_clip` / `with_name` / `with_z`
  - Fine-grained stroke: `with_line_width` / `with_line_cap` / `with_line_join` /
    `with_miter_limit` / `with_dash`
  - Fill: `with_fill_gradient` / `without_fill` / `without_stroke`
  - Shapes: `fill_stroke_rect` / `round_rect` / `stroke_circle` / `pie` / `arc`
  - Images: `draw_image` / `draw_image_at_size`
  - Text: `fill_rich_text` / `fill_text_max_width` / `with_text_align` / `with_text_baseline` /
    `with_max_width` / `with_text_color` / `measure_rich_text` / `measure_size`
  - Composition: `group(children)` / `layer(name)`

### Changed

- **Unified sizing contract across both backends.** The size passed to a renderer is the
  **output** size; `scale` is a pure *density* knob that divides it to obtain the user coordinate
  system (`viewBox = 输出尺寸 / scale` on the SVG side). Previously the SVG backend multiplied the
  size by `scale`, which silently double-scaled output for callers that had already applied the
  density themselves.
  - `SvgRenderer::new(0.0, 0.0)` still falls back to `scene 尺寸 × scale`, so size-omitting callers
    keep the old behaviour.
- **`Element::text()` / `Element::rich_text()` now typeset eagerly**, carrying a pre-computed
  `layout`. The SVG backend typesets via the browser while the raster one uses parley, so without
  a shared layout the SVG side had to *estimate* block dimensions from `font_size` — measured at
  ~20% overshoot on the text background rectangle, and inconsistent with `fit::scene_bounds`.
  - Empty spans / empty text skip typesetting and keep `layout: None`.
- **The raster backend now honours `Scene::background`** when no explicit `with_background` is set,
  matching the SVG backend. Callers that relied on a transparent canvas should pass
  `Color::TRANSPARENT` explicitly (an alpha-0 background is not painted).
- `Scene::scale` documentation now states the shared contract instead of the SVG-specific one.
- `register_font` is now visible **process-wide** (previously thread-local): each thread's context
  is a clone of a shared `fontique::Collection`, so fonts registered on one thread are seen by all
  threads, including ones started later.

### Fixed

- **PNG output was premultiplied.** vello's `Pixmap` stores premultiplied alpha, but PNG (and this
  crate's `Pixmap` RGBA8) use straight alpha — writing premultiplied values made every translucent
  pixel (anti-aliased edges, translucent fills, text edges) systematically darker.
- **Images ignored node/layer opacity.** `Element::Image` now composes its own opacity with
  `SceneNode::opacity`, matching all other primitives.
- **Aspect-ratio mismatch cropped content.** The raster backend scaled by width only; it now uses
  `min(sx, sy)` plus centering, matching SVG's default `preserveAspectRatio="xMidYMid meet"`.
- **Full-circle arcs rendered nothing on SVG.** SVG drops an `A` segment whose start and end points
  coincide, so a 100% pie slice produced no output; full turns are now split into two 180° arcs.
- **Gradient stops used 8-digit hex** (`#rrggbbaa`), which SVG 1.1 and most SVG→PDF toolchains do
  not understand; translucent stops now carry `stop-opacity`.
- **`SvgRenderer::new(0.0, 0.0)` ignored scene metadata**, emitting `width="0.00"` and dropping
  `Scene::background`; it now falls back to the scene's size, background and scale.
- **Huge image frames could exhaust memory.** A large frame combined with `ObjectFit::Cover` scaled
  the source up to gigabytes; intermediate bitmaps are now downsampled against a canvas-area budget,
  and fully offscreen images are culled before allocation.
- **Image scaling used straight-alpha interpolation**, producing dark halos around translucent
  edges; it now interpolates in premultiplied space.
- Canvas dimensions above `u16::MAX` were silently truncated by `as u16`; they are now clamped.
- Alpha conversions now round instead of truncating (50% opacity maps to 128, not 127).
- **README rewritten in English** and slimmed down (~163 → ~110 lines).

### Removed

- **`RectExt`** — its only member, `union`, is provided natively by kurbo ≥ 0.13 (as a `const fn`).
  Call `a.union(b)` directly; no trait import is needed.

### Breaking changes

| Change | Migration |
|---|---|
| `Ctx` drawing methods return `SceneNode` instead of `Element` | `scene.push(...)` / `layer.push(...)` are source-compatible (`From<Element> for SceneNode` still exists). Only code that names the type explicitly, e.g. `let e: Element = ctx.fill_rect(..)`, needs updating. |
| `Ctx::fill` is `Option<Fill>` instead of `Option<Color>` | `with_fill(Color)` is unchanged; read `.fill` as a `Fill`. |
| `Ctx::measure_text` returns `TextMeasure` instead of `Size` | Use `.size`, or call `measure_size()` to get the old `Size`. |
| SVG `width`/`height` no longer multiplied by `scale` | Callers that want a density-scaled canvas should pass the final size to the renderer (e.g. `new(w * scale, h * scale)`). Callers using `new(0.0, 0.0)` are unaffected. |
| Raster backend falls back to `Scene::background` | Pass `.with_background(Color::TRANSPARENT)` to keep a transparent canvas. |
| `RectExt` removed | Use kurbo's native `Rect::union`; drop the `RectExt` import. |

### Migration notes for downstream (liemermaid / liepress / liecharts)

- `lievisual = "0.2"`.
- **liemermaid**: `builder::fit_to_canvas` + `compute_bbox` (~200 lines) can be replaced by
  `fit::fit_scene(&mut scene, FitOptions::new().with_margin(8.0))`. The lievisual version additionally
  accounts for stroke width and node transforms, which the downstream match arms missed.
- **liecharts**: PNG output now defaults to an opaque white background (`Scene::background`).
  Pass `Color::TRANSPARENT` if a transparent canvas is required.
- **liepress**: unaffected — it already builds the scene at final pixel size and passes that size
  to the renderer; `scale` is metadata only, which is exactly the new contract. Its text path calls
  `layout_text` explicitly and builds `Element::Text` via struct literal, so eager typesetting does
  not apply.
- **liecharts**: unaffected by eager typesetting — `text_el` builds `Element::Text` via struct
  literal with `layout: None`, so the existing `compute_text_layouts` post-pass (which also swaps in
  `DEFAULT_FONT_STACK`) keeps working. The only visible change is the PNG background (above).
- **liemermaid**: three call sites use the `Element::text()` / `Element::rich_text()` constructors
  (`src/vir.rs:276`, `src/builder/paint/mod.rs:67` and `:124`) and will now typeset at construction
  time. The result should match the `measure` stage's own `layout_text`, but verify text rendering
  there. Note this also makes `compute_bbox` see a non-`None` layout for those nodes, which is
  strictly more accurate than the fallback it used before.

### Recommended adoption for downstream (not a rewrite)

Measured across the three crates: 57 `Element::*` struct literals, 30 constructor calls, and 32
`FillStrokeStyle` literals — all behind hand-rolled helper layers (`liemermaid::vir`, 386 lines;
`liecharts::pipeline::builder`) that already mirror most of `Ctx`'s surface (7–8 primitive
constructors plus 3 `FillStrokeStyle` shorthands, every one taking a `z: i32`).

Those helpers take **style as an argument**, whereas `Ctx` carries **style on itself**. For code
where every primitive has its own colour, mechanically switching to `Ctx` means a `clone()` per
primitive and reads worse — so a wholesale rewrite is *not* recommended. Instead:

1. **Adopt `fit` immediately** — replaces `liemermaid`'s `compute_bbox` + `fit_to_canvas` (~200
   lines) and fixes the stroke-width / transform bugs in the hand-written version.
2. **Adopt `Ctx` / `Path2D` for new code** — especially hand-built geometry (arrowheads, smooth
   paths), where `Path2D` reads far better than manual `BezPath` assembly.
3. **Keep the existing helper layers** — they are not wrong, and the paradigm mismatch makes
   mechanical migration a net loss.

[Unreleased]: https://github.com/zzzdong/lievisual/compare/v0.3.3...HEAD
[0.3.3]: https://github.com/zzzdong/lievisual/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/zzzdong/lievisual/compare/v0.3.0...v0.3.2
[0.3.0]: https://github.com/zzzdong/lievisual/compare/v0.2.0...v0.3.0
[0.2.0-beta.2]: https://github.com/zzzdong/lievisual/compare/v0.2.0-beta.1...v0.2.0-beta.2
[0.2.0-beta.1]: https://github.com/zzzdong/lievisual/compare/v0.1.4...v0.2.0-beta.1
[0.2.0]: https://github.com/zzzdong/lievisual/compare/v0.1.4...v0.2.0
