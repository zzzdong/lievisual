//! Rendering backend trait and default traversal logic.
//!
//! # 无状态契约
//!
//! [`Renderer`] **不持有绘制状态**：每次绘制调用都带上它需要的全部状态（[`DrawCtx`]：
//! 已合成的变换 / 颜色矩阵 / 抗锯齿），作用域只保留唯一一对
//! [`Renderer::push_composite`] / [`Renderer::pop_composite`]（真正的离屏合成语义）。
//!
//! 这样做的理由与 `vello` / `tiny-skia` 的无状态 API 一致：
//!
//! - **结构上不可能"忘记设置/恢复"**：没有隐式上下文，也就没有漏掉 `pop` 导致的污染；
//! - **后端不需要镜像状态**：以前光栅后端要自己维护 `transform_stack` / `color_matrix_stack`
//!   才能算出"当前矩阵"（用于渐变 paint transform、文本基准、图片剔除），现在这些值由
//!   遍历显式下传，只有一处来源；
//! - **跨 crate 传递安全**：调用方把 [`Scene`] 交给后端（或把后端借给上层）时，不必约定
//!   "谁负责设置哪些状态"。
//!
//! 遍历（[`Renderer::render_scene`] → [`Renderer::render_node`]）由**默认实现**完成：排序、
//! 可见性、子树属性组合、`Group` 递归、图层处理，全部在此处，后端只需要实现叶子绘制与
//! 合成作用域。
//!
//! Convention for new primitives: every `draw_*` has a default implementation that
//! converts the geometry into a [`kurbo::BezPath`] and delegates to [`Renderer::draw_path`],
//! so a new backend renders correctly even without overriding them. Backends may override
//! these to emit native markup (e.g. SVG `<ellipse>` / `<rect rx>`).
//!
//! `draw_image` / `push_composite` / `pop_composite` **没有默认实现**：漏一个就静默丢内容或
//! 丢合成效果，必须在编译期逼新后端表态（像素后端不需要名字时，`Composite::name` 忽略即可）。

use crate::geometry::{Point, Rect, Transform, Vec2};
use crate::scene::{
    BlendMode, Clip, ColorMatrix, Element, FillStrokeStyle, Filter, Layer, Mask, NodeKind, Scene,
    SceneNode, Stroke,
};
use kurbo::Shape;

pub use svg::{SvgRenderer, SvgSizing};
pub use vello_pixmap::{RenderQuality, VelloPixmapRenderer};

/// 纯像素搬运（预乘转换 / vello 位图 ↔ RGBA8 / 缩放重采样），不含渲染状态。
mod raster;
mod svg;
mod vello_pixmap;

/// Build an arc path in the screen (y-down) coordinate system, geometrically identical to the
/// SVG backend's `arc_path_d`.
///
/// The scene (consistent across SVG / vello) uses a y-down coordinate system: origin at the
/// top-left, y downward, 0 angle along +x, and positive angles clockwise. kurbo::Arc, however,
/// samples mathematically in y-up: `start=(cx+r·cos a, cy+r·sin a)` with a positive sweep being
/// counterclockwise.
///
/// Here we reuse kurbo's mature Bézier arc approximation (`to_path`) and then apply a
/// y-up → y-down coordinate mapping so the sampled arc aligns exactly with the SVG backend's
/// `arc_path_d` formula, avoiding a vertical mirror between the two backends' arcs / pies:
/// 1. Negate the center y and angles to construct the "to-be-flipped" arc in the math plane;
/// 2. Apply a whole y-axis flip `Affine(1,0,0,-1)` to map math coordinates back to screen.
pub(crate) fn arc_path_y_down(
    center: Point,
    radii: Vec2,
    start_angle: f64,
    sweep_angle: f64,
) -> kurbo::BezPath {
    // Scene y-down → math y-up: negate the center y and angle signs (0 angle unchanged,
    // clockwise/counterclockwise swap).
    let arc = kurbo::Arc::new(
        (center.x, -center.y),
        (radii.x, radii.y),
        -start_angle,
        -sweep_angle,
        0.0,
    )
    .to_path(0.1);
    // Math y-up → scene y-down: flip the whole y-axis (x unchanged).
    let mut path = arc;
    path.apply_affine(kurbo::Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, 0.0]));
    path
}

/// 一次绘制调用所需的**全部**状态：不可变、随递归下传，后端不保存其中的任何一份。
///
/// 三个字段都是**已合成**的绝对值（沿图层 / 容器 / 节点累加过），所以后端拿到就可以直接
/// 用，不需要再查"当前状态是什么"。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawCtx {
    /// 已合成的用户坐标 → 设备坐标变换（含节点的 `Transform`、图层变换，以及后端自己的
    /// 基准变换如 `scale` / `meet` 适配）。后端在每次绘制时显式应用它。
    pub transform: Transform,
    /// 已合成的颜色矩阵：**烘进 paint 颜色**（与 SVG 端一致，逐像素相同）。见
    /// [`crate::scene::ColorMatrix`]。
    pub color_matrix: ColorMatrix,
    /// 是否抗锯齿（沿子树继承，默认 `true`）。
    ///
    /// **后端的落地粒度不同**：SVG 端是逐 shape 的 `shape-rendering`，所以逐节点都精确；
    /// 栅格端（`vello_cpu`）的别名阈值是 context 级设置，只能在整帧上取一个值——将来会按
    /// 「所有可见叶子都显式 `Some(false)` 才整帧关闭」的规则降级。见
    /// `docs/vello-stateless-migration.md`。
    pub antialias: bool,
}

impl Default for DrawCtx {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl DrawCtx {
    /// 根作用域：无变换、无颜色矩阵、开启抗锯齿。
    pub const IDENTITY: Self = Self {
        transform: Transform::IDENTITY,
        color_matrix: ColorMatrix::IDENTITY,
        antialias: true,
    };

    /// 在父状态之上叠加一个节点的子树属性（纯函数：`transform` / `color_matrix` /
    /// `antialias` 三个字段各自合成，其余节点属性见 [`Composite`]）。
    #[must_use]
    pub fn with_node(self, node: &SceneNode) -> Self {
        let mut ctx = self;
        if let Some(t) = node.transform {
            ctx.transform = ctx.transform.then(&t);
        }
        if let Some(m) = node.color_matrix {
            ctx.color_matrix = m.then(ctx.color_matrix);
        }
        if let Some(a) = node.antialias {
            ctx.antialias = a;
        }
        ctx
    }

    /// 叠加一个变换（子变换先应用，再应用已有的：`self.transform.then(&t)`）。
    #[must_use]
    pub fn with_transform(self, t: Transform) -> Self {
        Self {
            transform: self.transform.then(&t),
            ..self
        }
    }

    /// 叠加一个颜色矩阵（子矩阵先应用，再应用祖先的）。
    #[must_use]
    pub fn with_color_matrix(self, m: ColorMatrix) -> Self {
        Self {
            color_matrix: m.then(self.color_matrix),
            ..self
        }
    }

    /// 覆盖抗锯齿设置。
    #[must_use]
    pub fn with_antialias(self, enabled: bool) -> Self {
        Self {
            antialias: enabled,
            ..self
        }
    }

    /// [`DrawCtx::transform`] 的 kurbo 形式（后端直接喂给 `set_transform` / `Affine` 参数）。
    #[must_use]
    pub fn affine(&self) -> kurbo::Affine {
        self.transform.to_kurbo()
    }

    /// 把颜色烘进 [`DrawCtx::color_matrix`]（所有 paint 颜色的唯一出口）。
    #[must_use]
    pub fn paint_color(&self, c: crate::geometry::Color) -> crate::geometry::Color {
        self.color_matrix.apply(c)
    }
}

/// 后端视角的**合成作用域**：一组"以子树合成结果为对象"的效果。
///
/// 与 [`crate::scene::NodeScope`] 的分工：`NodeScope` 是 IR 侧的完整节点属性描述（含
/// `transform` / `color_matrix` / `antialias`）；其中那三项已经折进 [`DrawCtx`]（它们是逐笔
/// 绘制的状态，不是合成效果），因此这里只保留真正需要离屏 / 作用域语义的字段。
///
/// 应用顺序（由内到外）与 CSS 一致：`clip → filter → opacity → blend → mask`，
/// `name` 只是给"可引用 id"的后端（SVG / PDF）贴标签。
#[derive(Debug, Clone, Copy, Default)]
pub struct Composite<'a> {
    /// 裁剪形状（局部用户坐标，用 [`DrawCtx::transform`] 变换）。
    pub clip: Option<&'a Clip>,
    /// 子树透明度，`1.0` = 无作用域。
    pub opacity: f64,
    /// 与背景合成时的混合模式。
    pub blend_mode: BlendMode,
    /// 帧大小的 alpha 遮罩。
    pub mask: Option<&'a Mask>,
    /// 离屏后处理（模糊 / 投影）。
    pub filter: Option<&'a Filter>,
    /// 可选名字（SVG `id`）。
    pub name: Option<&'a str>,
}

impl Composite<'_> {
    /// 是否什么都不做（后端可以整段跳过，不建离屏层）。
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.clip.is_none()
            && self.opacity == 1.0
            && self.blend_mode.is_normal()
            && self.mask.is_none()
            && self.filter.is_none()
            && self.name.is_none()
    }
}

/// Rendering backend interface (**stateless**: every call carries the state it needs).
///
/// Callers (liecharts / liemermaid / liepress) build a [`Scene`] and then pick a
/// `Renderer` implementation to emit the target medium. Adding a backend does not affect
/// the intermediate representation, and a backend never has to guess the ambient state.
pub trait Renderer {
    // ---- 叶子绘制：`ctx` 已包含该图元落地所需的全部状态 ---------------------------

    /// Draw an axis-aligned rectangle.
    fn draw_rect(&mut self, rect: Rect, style: &FillStrokeStyle, ctx: &DrawCtx);

    /// Draw a circle.
    fn draw_circle(&mut self, center: Point, radius: f64, style: &FillStrokeStyle, ctx: &DrawCtx);

    /// Draw an ellipse (`radii` are the two semi-axis lengths, `rotation` is the angle
    /// around the center).
    fn draw_ellipse(
        &mut self,
        center: Point,
        radii: Vec2,
        rotation: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        let path =
            kurbo::Ellipse::new((center.x, center.y), (radii.x, radii.y), rotation).to_path(0.1);
        self.draw_path(&path, style, true, ctx);
    }

    /// Draw a rounded rectangle with a uniform corner radius.
    fn draw_rounded_rect(
        &mut self,
        rect: Rect,
        radius: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        self.draw_rounded_rect_radii(rect, crate::scene::CornerRadii::uniform(radius), style, ctx);
    }

    /// Draw a rounded rectangle with **per-corner** radii.
    ///
    /// The default builds a Bézier path (kurbo `RoundedRectRadii`) and delegates to
    /// [`Renderer::draw_path`], so any backend can render it. A backend with a native rounded-rect
    /// tag (SVG's `<rect rx="…">`) should only use it for the *uniform* case — `<rect rx>` cannot
    /// express four different radii — which is exactly what [`Renderer::draw_element`] arranges:
    /// it routes a uniform `Element::RoundedRect` to [`Renderer::draw_rounded_rect`] and a
    /// per-corner one here.
    fn draw_rounded_rect_radii(
        &mut self,
        rect: Rect,
        radii: crate::scene::CornerRadii,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        let path = kurbo::RoundedRect::from_rect(rect, radii.to_kurbo()).to_path(0.1);
        self.draw_path(&path, style, true, ctx);
    }

    /// Draw a line segment.
    fn draw_line(&mut self, start: Point, end: Point, style: &Stroke, ctx: &DrawCtx);

    /// Draw a polyline (multiple connected segments, open, stroke only).
    fn draw_polyline(&mut self, points: &[Point], style: &Stroke, ctx: &DrawCtx);

    /// Draw a polygon (closed, filled + optional stroke).
    fn draw_polygon(&mut self, points: &[Point], style: &FillStrokeStyle, ctx: &DrawCtx) {
        let mut path = kurbo::BezPath::new();
        if let Some(p0) = points.first() {
            path.move_to((p0.x, p0.y));
            for p in &points[1..] {
                path.line_to((p.x, p.y));
            }
            path.close_path();
        }
        self.draw_path(&path, style, false, ctx);
    }

    /// Draw an arc (open, stroke only).
    fn draw_arc(
        &mut self,
        center: Point,
        radii: Vec2,
        start_angle: f64,
        sweep_angle: f64,
        style: &Stroke,
        ctx: &DrawCtx,
    ) {
        let path = crate::render::arc_path_y_down(center, radii, start_angle, sweep_angle);
        let style = FillStrokeStyle {
            blend: None,
            fill: None,
            stroke: Some(style.clone()),
        };
        self.draw_path(&path, &style, false, ctx);
    }

    /// Draw a pie sector (closed, including the two radius edges from the center to the
    /// arc endpoints, filled + optional stroke).
    fn draw_pie(
        &mut self,
        center: Point,
        radius: f64,
        start_angle: f64,
        sweep_angle: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        let mut path = kurbo::BezPath::new();
        path.move_to((center.x, center.y));
        let arc = crate::render::arc_path_y_down(
            center,
            Vec2::new(radius, radius),
            start_angle,
            sweep_angle,
        );
        // The arc path starts with MoveTo(start); replace it with LineTo(start) so the whole
        // path becomes `M center L start [arc...] end Z` -- a true pie sector (with the center
        // vertex and the two radius edges), matching the SVG backend's `M center L start A end Z`.
        let mut els = arc.elements().iter();
        if let Some(kurbo::PathEl::MoveTo(p0)) = els.next() {
            path.line_to(*p0);
            for el in els {
                path.push(*el);
            }
        } else {
            path.extend(arc);
        }
        path.close_path();
        self.draw_path(&path, style, false, ctx);
    }

    /// Draw a path (optionally closed for fill or stroke).
    fn draw_path(&mut self, path: &kurbo::BezPath, style: &FillStrokeStyle, closed: bool, ctx: &DrawCtx);

    /// Draw a path with a linear-gradient fill.
    fn draw_gradient_path(
        &mut self,
        path: &kurbo::BezPath,
        gradient: &crate::scene::LinearGradient,
        stroke: Option<&crate::scene::Stroke>,
        ctx: &DrawCtx,
    );

    /// Draw text. The styled `spans` are the core content; when `layout` is provided it
    /// takes precedence.
    ///
    /// Non-parley backends (e.g. SVG) should concatenate the `spans` into plain text;
    /// `style` provides block-level placement (`align` / `baseline` / `rotation` /
    /// `max_width`).
    fn draw_text(
        &mut self,
        spans: &[crate::text::RichSpan],
        position: Point,
        style: &crate::text::TextStyle,
        layout: Option<&crate::text::TextLayout>,
        ctx: &DrawCtx,
    );

    /// Draw an image: `image` is a self-contained RGBA8 bitmap and `frame` is the display
    /// rectangle (pt/px coordinates).
    ///
    /// The backend consumes `image.pixmap` directly (already decoded, **no further
    /// decoding needed**) and maps it onto `frame` according to `image.object_fit`.
    ///
    /// **必需方法**（无默认实现）：忘了覆盖就静默丢图；不需要画图的后端请写一个带注释的空实现。
    fn draw_image(&mut self, image: &crate::SceneImage, frame: Rect, opacity: f64, ctx: &DrawCtx);

    // ---- 合成作用域（唯一保留的一对）---------------------------------------------

    /// 打开一个合成作用域：直到 [`Renderer::pop_composite`] 为止绘制的内容，按 `composite`
    /// 描述整体合成（clip / filter / opacity / blend / mask），并沿用 `ctx` 的变换与颜色矩阵。
    ///
    /// `composite.is_identity()` 时遍历根本不会调用这里——所以实现无需处理"空作用域"。
    /// 调用方保证 push / pop 成对且中间不被打断，因此实现**不需要**记录"弹几次"。
    fn push_composite(&mut self, composite: &Composite<'_>, ctx: &DrawCtx);

    /// 关闭 [`Renderer::push_composite`] 打开的作用域（传同一个 `composite`，便于实现按字段
    /// 逆序还原，无需自己记账）。
    fn pop_composite(&mut self, composite: &Composite<'_>, ctx: &DrawCtx);

    // ---- 遍历（默认实现，后端几乎不需要覆盖）-------------------------------------

    /// Render the whole scene (default traversal). A backend may override this to capture
    /// [`Scene`] metadata (title / description / scale) or to establish a base transform, then
    /// call [`Renderer::render_scene_with_ctx`].
    fn render_scene(&mut self, scene: &Scene) {
        self.render_scene_with_ctx(scene, &DrawCtx::IDENTITY);
    }

    /// Render the whole scene with an explicit base state: the default `nodes` layer first
    /// (bottom-most), then each [`Layer`] bottom-to-top.
    ///
    /// A backend whose drawing space is not the scene space (raster: density / `meet` fit /
    /// region origin) passes that composed transform as `ctx.transform`.
    fn render_scene_with_ctx(&mut self, scene: &Scene, ctx: &DrawCtx) {
        self.render_children(&scene.nodes, ctx);
        for layer in &scene.layers {
            self.render_layer(layer, ctx);
        }
    }

    /// Draw a slice of nodes in stable ascending `z_index` order.
    fn render_children(&mut self, nodes: &[SceneNode], ctx: &DrawCtx) {
        for node in SceneNode::ordered(nodes) {
            self.render_node(node, ctx);
        }
    }

    /// Render a single layer: fold the layer transform into the context, then render its nodes
    /// (and wrap them in one composite scope when the layer has compositing attributes).
    fn render_layer(&mut self, layer: &Layer, ctx: &DrawCtx) {
        if !layer.visible {
            return;
        }
        let ctx = match layer.transform {
            Some(t) => ctx.with_transform(t),
            None => *ctx,
        };
        let scope = layer.scope();
        let composite = scope.composite();
        if composite.is_identity() {
            self.render_children(&layer.nodes, &ctx);
        } else {
            self.push_composite(&composite, &ctx);
            self.render_children(&layer.nodes, &ctx);
            self.pop_composite(&composite, &ctx);
        }
    }

    /// Render a single node: skip if hidden, fold its subtree attributes into the context, wrap
    /// its content in one composite scope when needed, then draw a leaf or recurse into children.
    fn render_node(&mut self, node: &SceneNode, ctx: &DrawCtx) {
        if !node.visible {
            return;
        }
        let ctx = ctx.with_node(node);
        let scope = node.scope();
        let composite = scope.composite();
        if composite.is_identity() {
            self.render_content(node, &ctx);
        } else {
            self.push_composite(&composite, &ctx);
            self.render_content(node, &ctx);
            self.pop_composite(&composite, &ctx);
        }
    }

    /// The node's **drawing content**: a leaf primitive or a container's children.
    fn render_content(&mut self, node: &SceneNode, ctx: &DrawCtx) {
        match &node.kind {
            // A container: children are drawn stably by ascending z_index (the same recursion
            // used by layers / the default node list).
            NodeKind::Group(children) => self.render_children(children, ctx),
            // A leaf: dispatch to the atomic drawing method.
            NodeKind::Draw(element) => self.draw_element(element, ctx),
        }
    }

    /// Draw one leaf primitive, dispatching to the atomic `draw_*` methods.
    ///
    /// This is the single place that knows every [`Element`] variant; a backend (or a custom pass)
    /// that wants to draw an element outside the standard traversal can reuse it.
    fn draw_element(&mut self, element: &Element, ctx: &DrawCtx) {
        match element {
            Element::Rect { rect, style } => self.draw_rect(*rect, style, ctx),
            Element::Circle {
                center,
                radius,
                style,
            } => self.draw_circle(*center, *radius, style, ctx),
            Element::Ellipse {
                center,
                radii,
                rotation,
                style,
            } => self.draw_ellipse(*center, *radii, *rotation, style, ctx),
            // A native rounded-rect tag can only carry one radius, so a per-corner shape goes
            // through the (path-based) radii entry point instead.
            Element::RoundedRect { rect, radii, style } => {
                if radii.is_uniform() {
                    self.draw_rounded_rect(*rect, radii.uniform_value(), style, ctx);
                } else {
                    self.draw_rounded_rect_radii(*rect, *radii, style, ctx);
                }
            }
            Element::Line { start, end, style } => self.draw_line(*start, *end, style, ctx),
            Element::Polyline { points, style } => self.draw_polyline(points, style, ctx),
            Element::Polygon { points, style } => self.draw_polygon(points, style, ctx),
            Element::Arc {
                center,
                radii,
                start_angle,
                sweep_angle,
                style,
            } => self.draw_arc(*center, *radii, *start_angle, *sweep_angle, style, ctx),
            Element::Pie {
                center,
                radius,
                start_angle,
                sweep_angle,
                style,
            } => self.draw_pie(*center, *radius, *start_angle, *sweep_angle, style, ctx),
            Element::Path {
                path,
                style,
                closed,
            } => self.draw_path(path, style, *closed, ctx),
            Element::Image {
                image,
                frame,
                opacity,
            } => self.draw_image(image, *frame, *opacity, ctx),
            Element::GradientPath {
                path,
                gradient,
                stroke,
            } => self.draw_gradient_path(path, gradient, stroke.as_ref(), ctx),
            Element::Text {
                spans,
                position,
                style,
                layout,
            } => self.draw_text(spans, *position, style, layout.as_deref(), ctx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DrawCtx;
    use crate::geometry::{Point, Vec2};

    /// The screen (y-down) endpoint formula, identical to the SVG backend's `arc_path_d`.
    /// start = (cx + rx·cos a, cy + ry·sin a), end = (cx + rx·cos(a+s), cy + ry·sin(a+s)).
    fn expected_screen_points(
        center: Point,
        radii: Vec2,
        start_angle: f64,
        sweep_angle: f64,
    ) -> (Point, Point) {
        let start = Point::new(
            center.x + radii.x * start_angle.cos(),
            center.y + radii.y * start_angle.sin(),
        );
        let end_angle = start_angle + sweep_angle;
        let end = Point::new(
            center.x + radii.x * end_angle.cos(),
            center.y + radii.y * end_angle.sin(),
        );
        (start, end)
    }

    /// Verify that the arc endpoints generated by the vello backend's `arc_path_y_down` match
    /// the SVG `arc_path_d` formula, ensuring the pie/arc shapes drawn by both backends align
    /// exactly (they were once vertically mirrored because kurbo's math coordinates were not
    /// flipped).
    #[test]
    fn arc_y_down_matches_svg_geometry() {
        let cases = [
            (
                Point::new(300.0, 320.0),
                Vec2::new(70.0, 70.0),
                0.0f64,
                std::f64::consts::FRAC_PI_2,
            ),
            (
                Point::new(300.0, 320.0),
                Vec2::new(70.0, 70.0),
                std::f64::consts::FRAC_PI_2,
                std::f64::consts::FRAC_PI_2,
            ),
            (
                Point::new(300.0, 320.0),
                Vec2::new(70.0, 70.0),
                std::f64::consts::PI,
                -std::f64::consts::FRAC_PI_2,
            ),
            (Point::new(100.0, 100.0), Vec2::new(40.0, 20.0), 0.4, 2.7),
        ];
        for (center, radii, a, s) in cases {
            let path = crate::render::arc_path_y_down(center, radii, a, s);
            // Pure arc path: elements start with MoveTo(start), then CurveTo endpoints are
            // appended in order, so pts[0] is the arc start and pts[last] is the arc end.
            let pts: Vec<Point> = path
                .elements()
                .iter()
                .filter_map(|el| match el {
                    kurbo::PathEl::MoveTo(p)
                    | kurbo::PathEl::LineTo(p)
                    | kurbo::PathEl::QuadTo(_, p)
                    | kurbo::PathEl::CurveTo(_, _, p) => Some(Point::new(p.x, p.y)),
                    kurbo::PathEl::ClosePath => None,
                })
                .collect();
            let n = pts.len();
            assert!(n >= 2, "arc path should have at least 2 points");
            let got_start = pts[0];
            let got_end = pts[n - 1];
            let (exp_start, exp_end) = expected_screen_points(center, radii, a, s);
            let eps = 1e-6;
            assert!(
                (got_start.x - exp_start.x).abs() < eps && (got_start.y - exp_start.y).abs() < eps,
                "start mismatch: got {:?} expected {:?} (center={:?} radii={:?} a={} s={})",
                got_start,
                exp_start,
                center,
                radii,
                a,
                s
            );
            assert!(
                (got_end.x - exp_end.x).abs() < eps && (got_end.y - exp_end.y).abs() < eps,
                "end mismatch: got {:?} expected {:?} (center={:?} radii={:?} a={} s={})",
                got_end,
                exp_end,
                center,
                radii,
                a,
                s
            );
        }
    }

    /// `DrawCtx` 的合成顺序：子变换先应用、祖先变换后应用（与 `Renderer` 的递归一致）。
    #[test]
    fn draw_ctx_composes_transform_child_first() {
        let ctx = DrawCtx::IDENTITY
            .with_transform(crate::geometry::Transform::rotate(std::f64::consts::FRAC_PI_2))
            .with_transform(crate::geometry::Transform::translate(10.0, 0.0));
        let p = ctx.transform.apply_point(Point::new(0.0, 0.0));
        // Canvas 顺序：translate 在旋转之后的局部坐标里，所以 (0,0) → (0,10)。
        assert!(p.x.abs() < 1e-9 && (p.y - 10.0).abs() < 1e-9, "got {p:?}");
    }
}
