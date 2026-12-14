# 对接 vello_cpu 无状态 API（迁移预案）

> 目标：把「参考上游实现改进自己设计」的结论，以及「等 0.6 发布后如何最小化改动」的清单固定下来。
> **当前不修改任何 `vello_cpu` 调用点，也不改依赖版本**——上游变更尚未发布。
>
> 2026-12-14 更新：与本文件无关、但由同一份对照引出的三项能力缺口（栅格设置透传 / 逐图元混合 /
> clip 零拷贝）已在未发布的工作区里落地（并入 **0.4.0**），见 `docs/roadmap-lievisual.md` §5。本文件保留为
> **0.6 API 迁移清单**，`vello_pixmap.rs` 里的 `NOTE(vello-0.6)` 标记仍然有效。

参考提交（`linebender/vello`）：

- `117fee0b` *sparse_strips: Pass draws, clips and layers as structs (#2144)* —— 引入
  `vello_common::draw::Draw` / `Clip` / `Layer` 这套「绘制用值表达」的词汇表。
- `9e3f8d26` *sparse_strips: Move to a stateless API model (#2121)* —— `RenderContext` 不再持有绘制状态。

我们的基线是 crates.io 上的 `vello_cpu 0.5.0`（有状态）。lievisual 自身已经把**后端契约**
改成了无状态（`DrawCtx` + `Composite`，并入未发布的 0.4.0），所以这次迁移只发生在适配层内部。

**发布计划**：本文件描述的全部改动留在 **0.5.0** —— 等 `vello_cpu` 无状态版本正式发布后适配，
再一并发布。

---

## 1. 上游改了什么（0.5.0 → 未发布版本）

| 0.5.0（当前） | 新版本 | 说明 |
|---|---|---|
| `fill_path(&mut self, path)` | `fill_path(&path, Fill, paint: impl Into<Paint>, transform: Affine, mask: Option<&Mask>)` | 画笔/填充规则/变换/遮罩全部成为参数 |
| `stroke_path(&mut self, path)` | `stroke_path(&path, &Stroke, paint, transform, mask)` | 同上 |
| `fill_rect(&mut self, &rect)` / `stroke_rect` | 同签名扩展 | |
| `set_paint` / `set_stroke` / `set_transform` / `set_fill_rule` / `set_mask` / `set_blend_mode` / `set_tint` / `set_filter_effect`（及 `reset_*`、getter） | **全部移除** | 也就不存在"忘记复位" |
| `set_paint_transform` / `reset_paint_transform` | `Paint::with_transform(..)`（值） | 无需复位 |
| `push_layer(clip: Option<&BezPath>, blend: Option<..>, opacity: Option<..>, mask: Option<Mask>, filter: Option<Filter>)` | `push_layer(Layer<'_>, transform: Affine)`，`Layer { clip, blend_mode, opacity, mask, filter }` + `with_*` | 一个结构 + 显式变换 |
| `push_clip_layer / push_blend_layer / push_opacity_layer / push_mask_layer / push_filter_layer` | **移除** | 统一到 `push_layer` |
| `push_clip_layer(&path)` | `push_clip_path(clip: impl Into<Clip<'a>>, transform: Affine)` | clip 变成 `&'a BezPath` 借用 + 必须带变换 |
| `set_aliasing_threshold(Option<u8>)` | `RenderSettings::aliasing_threshold`（context 级，跨 `reset` 保留） | **逐节点 AA 不再可行** |
| `save_current_state` / `take_current_state` / `restore_state` | **移除** | |
| `RenderContext: glifo::DrawSink / GlyphRenderer` | 用 `RenderContext::glyph_run(resources, font, paint, transform, mask)` | lievisual 未使用 DrawSink |
| `Stroke` 默认值：bevel join + butt cap | round join + round cap | lievisual 始终显式设置 cap/join，**不受影响** |
| 非隔离 clip 只裁每个图元 | 非隔离 clip 限制可见区域；`pop_clip` / `pop_layer` 的 panic 规则更严 | 我们的 push 顺序（clip 在外、layer 在内）符合新规则 |

`render(&self, target, resources)` 在 0.5.0 就已经是 `&self`，无变化；多线程下建议先 `flush()`。

---

## 2. 上游设计对我们设计的印证与借鉴

### 2.1 已被上游独立印证的选择（保持）

1. **「一次绘制 = 一个值」**。他们用 `Draw { path, fill, paint, transform, mask }`；我们用
   `draw_*(…, ctx: &DrawCtx)`。结构相同：状态不再挂在 context 上。
2. **「作用域 = 一个结构 + 显式变换」**。`push_layer(Layer, transform)` 与我们的
   `push_composite(&Composite, &DrawCtx)` 一一对应——0.5.0 收敛成「唯一一对 push/pop」是对的。
3. **删掉 save/restore 与全部 setter/getter**。与我们删掉 9 对 `push_*/pop_*` 同理。

### 2.2 值得吸收、但与 API 版本无关的改进（按性价比排序）

| 改进点 | 上游做法 | 我方现状 | 建议 |
|---|---|---|---|
| 逐绘制 blend | `Paint::with_blend_mode` | 只有 layer 级 blend（IR 无逐图元 blend） | **暂不加**：SVG 端逐图元混合需额外 `<g style="mix-blend-mode">`，会引入跨后端差异。记入 roadmap |
| clip 零拷贝 | `Clip<'a>` 借用 `&'a BezPath` | `Clip::to_bezpath()` 每次分配一个新 BezPath | 低优先：可加 `Clip::to_bezpath_into(&mut BezPath)` 复用缓冲（栅格端每个复合作用域一次） |
| 栅格质量/线程设置 | `RenderSettings { level, num_threads }` + `RasterizerSettings`（速度/质量） | 完全没暴露，`Resources::new()` 写死 | **建议下一个独立 PR**：`with_threads` / `with_quality`（0.5.0 已有 `new_with` / `render_with`） |
| 字形资源调优 | `Resources::with_memory_settings` / `with_hint_cache_config` | 内部 `Resources::new()` | 同上，可择机暴露 |
| mask 的两种用法 | 逐绘制 `mask` 参数 **或** 层 mask，并明确讲清差异 | 只有层 mask | 观察项：若上游/下游需要"逐图元遮罩"，IR 需在 `Element` 上加 mask；不建议现在改 |

---

## 3. 迁移清单（发布后逐条替换）

只改 `src/render/vello_pixmap.rs`，其余模块（`render/mod.rs`、`scene.rs`、`svg.rs`、`text/*`）不动。

| # | 位置 | 现在（0.5.0） | 迁移后 |
|---|---|---|---|
| 1 | `VelloPixmapRenderer::new` | `RenderContext::new(w, h)` | `RenderSettings` 需要 `aliasing_threshold` 时改用 `RenderContext::new_with(w, h, settings)` |
| 2 | `begin_frame` | `ctx.set_aliasing_threshold(..)`（每帧） | 由 `RenderSettings` 决定；帧内不再逐笔设置 |
| 3 | `set_ctx` | `set_transform` + `set_aliasing_threshold` | **整个函数删除**（两件事分别变成参数与 settings） |
| 4 | `paint_path` | `set_paint` + `fill_path(path)` / `set_stroke` + `stroke_path(path)` | `fill_path(path, Fill::NonZero, paint, tf, None)` / `stroke_path(path, &kurbo_stroke, paint, tf, None)` |
| 5 | `paint_for`（新 helper，替代 `set_fill` + `set_gradient_paint`） | 渐变：`set_paint_transform(inverse)` + 填充 + `reset_paint_transform` | `Paint::from(Gradient).with_transform(inverse)`；**复位逻辑消失** |
| 6 | 图片作为画笔 | 同上 + `set_paint_transform(user_to_image * inv)` | `Paint::new_image(brush).with_transform(user_to_image * inv)` |
| 7 | `build_mask` | `mask_ctx.set_transform(..)` + `set_paint` + `fill_path` | `mask_ctx.fill_path(shape, Fill::NonZero, paint, tf, None)` |
| 8 | `push_composite` | `push_layer(None/Some…)` × 4 + `push_clip_path(path)` | 一个 `push_layer(Layer::default().with_opacity/…with_clip(&path), ctx.affine())`；纯 clip 仍可用 `push_clip_path(&path, ctx.affine())` |
| 9 | `pop_composite` | 逐字段 `pop_layer` / `pop_clip` | 与 push 对称（层数由同一个 `Composite` 推导） |
| 10 | `draw_text` | `glyph_run(&mut resources, &font).font_size(s).fill_glyphs(g)` | `glyph_run(&mut resources, &font, paint, tf, None).font_size(s).fill_glyphs(g)` |
| 11 | `render_frame` | `ctx.render(&mut pixmap, &mut resources)` | 前面加 `ctx.flush()`（多线程必需，单线程无副作用） |

**关键语义陷阱**：新 API 里渐变/图片的坐标**默认随形状变换**（官方 `paints` 示例明确说明）。
lievisual 的契约是"渐变为绝对用户坐标"（对齐 SVG `gradientUnits="userSpaceOnUse"`），因此必须显式传
`paint.transform = inverse(形状变换)`。既有测试 `gradient_stays_in_user_space_under_node_transform`
正好是这条的回归锁，迁移时必须保持通过。

### 3.1 抗锯齿（唯一需要 IR 语义决策的点）

`aliasing_threshold` 变成 context 级 ⇒ `SceneNode::antialias` 在栅格端**不能逐节点生效**。
建议规则（已写进 `SceneNode::antialias` 的文档）：

- 整帧 AA 关闭 **当且仅当** 场景里所有可见叶子都显式 `Some(false)`；
- 其余情况保持 AA；SVG 端仍逐 shape 输出 `shape-rendering="crispEdges"`；
- 迁移时新增 `fn frame_antialias(scene: &Scene) -> bool`（遍历一次，O(nodes)），由
  `begin_frame` 决定 settings。

### 3.2 风险与验证

- 预期差异：AA 相关像素断言可能偏移 1 LSB（`region_equal_to_the_full_canvas_is_bit_identical`、
  sketch 排线裁剪等），需要复核而不是直接放宽容差。
- 必须保持通过的跨后端锁：渐变的用户空间、clip + opacity、多行文本分带、图片 object-fit/平铺、
  `render_scene_region` 与全窗一致。
- 依赖切换：等 `vello_cpu 0.6` 发布后 `cargo update -p vello_cpu`；若要在发布前验证，用
  `[patch.crates-io] vello_cpu = { path = "…/vello/vello_cpu" }`（**临时本地，勿提交**）。

---

## 4. 现在就做的零风险预留

1. `vello_pixmap.rs` 里在 6 个接缝点标 `NOTE(vello-0.6)`，迁移时按标记逐条替换（本条已落地）。
2. `DrawCtx::antialias` 与 `SceneNode::antialias` 的文档补上「栅格端粒度 = 整帧」的说明（已落地）。
3. 本文件即迁移清单；CHANGELOG 的 `Unreleased` 条目在真正切换时再写。
