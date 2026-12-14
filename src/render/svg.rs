//! SVG vector output backend.
//!
//! Purely declarative, without depending on vello / parley. Maps each [`Element`] to native
//! SVG tags:
//! - Rect/Circle/Ellipse/RoundedRect/Line/Polyline/Polygon → the corresponding SVG shape element.
//! - Arc/Pie → `<path d="...">` (SVG's native arc command `A`).
//! - Path/GradientPath → kurbo's SVG path serialization (`d` attribute).
//! - Text → `<text>` element (no parley dependency; the `layout` field is ignored, the browser
//!   does the typesetting).
//!
//! **Stateless**: the accumulated transform arrives per element in [`DrawCtx`] and is written as
//! an attribute on that element (`transform="matrix(…)"`), so there is no `<g transform>` state
//! stack — nested groups only appear for a [`Composite`] scope (`<g clip-path>` / `<g filter>` /
//! `<g opacity>` / `<g style="mix-blend-mode">` / `<g mask>` / `<g id>`). The scene's `title` /
//! `description` / `scale` are captured at [`Renderer::render_scene`].
//!
//! Gradients uniformly use `gradientUnits="userSpaceOnUse"` (user coordinates, consistent with
//! the IR's absolute coordinates).

use crate::geometry::{Color, Point, Rect, Transform, Vec2};
use crate::render::{Composite, DrawCtx, Renderer};
use crate::scene::{
    BlendMode, ColorMatrix, Fill, FillStrokeStyle, GradientSpread, GradientStop, LineCap, LineJoin,
    LinearGradient, Scene, SketchFill, SketchFillStyle, Stroke, SweepGradient,
};
use crate::text::TextStyle;
use kurbo::Shape as _;
use std::collections::HashMap;
use std::fmt::Write;

/// 根节点 `width` / `height` 的写法 —— 即 SVG **视口**尺寸的来源。
///
/// SVG 的视口（`width` / `height`）与用户坐标系（`viewBox`）是两回事：后者始终按
/// `输出尺寸 / scale` 输出，这里的选项只决定前者要不要写、怎么写。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SvgSizing {
    /// 写死输出尺寸：`width="{w}" height="{h}"`（默认）。
    ///
    /// 栅格 / 打印语义：文档在任意宿主下都是同一像素尺寸，不做任何自适应。
    #[default]
    Fixed,
    /// 只写 `viewBox`，省略 `width` / `height`：视口尺寸交给宿主 CSS 决定。
    ///
    /// SVG 2 中这两个属性的初始值是 `auto`（解析为 `100%`），配合 `viewBox` 的固有宽高比
    /// 即得到"跟随容器、等比缩放"的响应式行为。官方 mermaid 的
    /// `width="100%" style="max-width: Wpx"` 是同一效果的另一种写法 —— 需要给宽容器封顶
    /// 时，用 [`SvgRenderer::with_style`] 补一条 `max-width` 即可。
    Intrinsic,
}

/// SVG renderer: accumulates the SVG string.
pub struct SvgRenderer {
    buf: String,
    width: f64,
    height: f64,
    /// `None` → fall back to [`Scene::background`] (the Scene is the authoritative IR).
    background: Option<Color>,
    gradient_id: usize,
    clip_id: usize,
    mask_id: usize,
    filter_id: usize,
    /// Id counter for `<pattern>`s built from tiled images.
    image_id: usize,
    /// Hand-drawn fill patterns already emitted: index = `sk{n}` id, deduplicated by value so
    /// a hundred same-coloured cells share one `<pattern>`. Keyed by the active colour matrix too,
    /// since the tile's ink is baked with it.
    patterns: Vec<(SketchFill, ColorMatrix)>,
    /// 位图 → `data:` URI 缓存（PNG 编码 + base64 只做一次）。
    ///
    /// key = (像素缓冲首地址, 宽, 高)：缓存值里存着 `Pixmap` 的克隆，因此这些地址在整个
    /// 渲染过程中一直存活，不会被别的缓冲复用 → key 不会串号。同一张图被多个元素 / 平铺
    /// 填充复用时，省掉重复的 PNG 编码（每张都是几十到几百 KB）。
    image_uris: HashMap<(usize, u32, u32), (crate::Pixmap, String)>,
    title: Option<String>,
    description: Option<String>,
    /// `None` → fall back to [`Scene::scale`]; an explicit renderer value wins.
    scale: Option<f64>,
    /// Root `width` / `height` strategy (the viewport); `viewBox` is always emitted.
    sizing: SvgSizing,
    /// Extra CSS appended to the root's `style` attribute, e.g. `max-width: 130px`.
    style: Option<String>,
}

impl SvgRenderer {
    /// Create a renderer for an output canvas of `width × height` (scene units / px).
    ///
    /// A non-positive size means "unset": the value from the rendered [`Scene`] is then used,
    /// so `SvgRenderer::new(0.0, 0.0)` still produces a correctly sized document.
    pub fn new(width: f64, height: f64) -> Self {
        Self {
            buf: String::new(),
            width,
            height,
            background: None,
            gradient_id: 0,
            clip_id: 0,
            mask_id: 0,
            filter_id: 0,
            image_id: 0,
            patterns: Vec::new(),
            image_uris: HashMap::new(),
            title: None,
            description: None,
            scale: None,
            sizing: SvgSizing::Fixed,
            style: None,
        }
    }

    /// Explicit background color; when unset, [`Scene::background`] is used.
    #[must_use]
    pub fn with_background(mut self, bg: Color) -> Self {
        self.background = Some(bg);
        self
    }

    /// Output scale (pixel density): enlarges `width`/`height` while keeping `viewBox` unchanged.
    ///
    /// Takes precedence over [`Scene::scale`]; when unset, the scene's scale is used.
    #[must_use]
    pub fn with_scale(mut self, scale: f64) -> Self {
        self.scale = Some(scale);
        self
    }

    /// Root `width` / `height` strategy; see [`SvgSizing`].
    #[must_use]
    pub fn with_sizing(mut self, sizing: SvgSizing) -> Self {
        self.sizing = sizing;
        self
    }

    /// CSS appended to the root's `style` attribute (XML-attribute escaped).
    ///
    /// Used for things the backends cannot express: capping the rendered width
    /// (`max-width: 130px`), declaring a `background-color`, ...
    #[must_use]
    pub fn with_style(mut self, style: impl Into<String>) -> Self {
        self.style = Some(style.into());
        self
    }

    /// Document title.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Document description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Take the complete SVG document (including the `<svg>` root and background).
    ///
    /// Sizing contract (same as the raster backend): **the size given to
    /// [`SvgRenderer::new`] is the output size** — it lands verbatim in the root
    /// `width`/`height` attributes, and `viewBox` is that size divided by `scale`:
    ///
    /// ```text
    /// width/height = 输出尺寸            (SvgRenderer::new 传入)
    /// viewBox      = 0 0 (输出尺寸/scale) (绘制使用的用户坐标系)
    /// ```
    ///
    /// `scale` is therefore a *density* knob, applied symmetrically on both backends, and it
    /// never silently enlarges the output. To export a scene at 2× density, pass
    /// `new(w * 2.0, h * 2.0)` (the `new(0.0, 0.0)` fallback does this for you, treating
    /// `scene.width`/`scene.height` as logical size).
    ///
    /// That size only reaches the root `width` / `height` attributes under
    /// [`SvgSizing::Fixed`]; under [`SvgSizing::Intrinsic`] the viewport is left to the host
    /// CSS and only `viewBox` carries the geometry.
    pub fn into_string(self) -> String {
        let mut out = String::new();
        let scale = self.scale.unwrap_or(1.0);
        // viewBox 用"用户坐标系"：输出尺寸 / scale。scale=1 时与输出尺寸相同。
        let vw = self.width / scale;
        let vh = self.height / scale;
        let _ = write!(out, r#"<svg xmlns="http://www.w3.org/2000/svg""#);
        // 视口：写死输出尺寸，或省略让宿主 CSS 决定（见 SvgSizing）。
        if self.sizing == SvgSizing::Fixed {
            let _ = write!(
                out,
                r#" width="{:.2}" height="{:.2}""#,
                self.width, self.height
            );
        }
        let _ = write!(out, r#" viewBox="0 0 {:.2} {:.2}""#, vw, vh);
        if let Some(style) = &self.style {
            let _ = write!(out, r#" style="{}""#, escape_attr(style));
        }
        let _ = writeln!(out, ">");
        if let Some(t) = &self.title {
            let _ = writeln!(out, "<title>{}</title>", escape_text(t));
        }
        if let Some(d) = &self.description {
            let _ = writeln!(out, "<desc>{}</desc>", escape_text(d));
        }
        // Background rectangle (viewBox / user coordinates, so it always covers exactly the
        // logical canvas). Always output the full-canvas background so the base color is correct
        // (a transparent background is also an overlay layer, matching common-library semantics).
        let _ = write!(
            out,
            r#"<rect x="0" y="0" width="{:.2}" height="{:.2}""#,
            vw, vh
        );
        out.push_str(&color_attr_str(
            "fill",
            self.background.unwrap_or(Color::WHITE),
        ));
        let _ = writeln!(out, "/>");
        // content
        out.push_str(&self.buf);
        out.push_str("</svg>\n");
        out
    }

    fn next_gradient_id(&mut self) -> usize {
        let id = self.gradient_id;
        self.gradient_id += 1;
        id
    }
}

impl Renderer for SvgRenderer {
    fn render_scene(&mut self, scene: &Scene) {
        // Capture scene metadata, then reuse the default traversal. Values explicitly set on
        // the renderer take precedence; the rest falls back to the scene (the authoritative IR),
        // so `SvgRenderer::new(0.0, 0.0)` still yields a correctly sized document.
        self.title = scene.title.clone();
        self.description = scene.description.clone();
        // scale: an explicit renderer value wins, otherwise the scene's.
        let scale = self
            .scale
            .unwrap_or(if scene.scale.is_finite() && scene.scale > 0.0 {
                scene.scale
            } else {
                1.0
            });
        self.scale = Some(scale);
        if self.background.is_none() {
            self.background = Some(scene.background);
        }
        // Size fallback: treat `scene.width/height` as the **logical** size and multiply by
        // `scale` to get the output size.
        if self.width <= 0.0 {
            self.width = scene.width * scale;
        }
        if self.height <= 0.0 {
            self.height = scene.height * scale;
        }
        // The SVG user space *is* the viewBox (the root element carries `scale`), so the base
        // drawing state is the identity — nothing to set up here.
        self.render_scene_with_ctx(scene, &DrawCtx::IDENTITY);
    }

    fn draw_rect(&mut self, rect: Rect, style: &FillStrokeStyle, ctx: &DrawCtx) {
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" "#,
            rect.min_x(),
            rect.min_y(),
            rect.width(),
            rect.height()
        );
        self.apply_fill_stroke(&mut el, style, rect, ctx);
        let tf = self.tf_attr(ctx);
        el.push_str(&tf);
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_circle(&mut self, center: Point, radius: f64, style: &FillStrokeStyle, ctx: &DrawCtx) {
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<circle cx="{:.2}" cy="{:.2}" r="{:.2}" "#,
            center.x, center.y, radius
        );
        self.apply_fill_stroke(&mut el, style, square_bbox(center, radius), ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_ellipse(
        &mut self,
        center: Point,
        radii: Vec2,
        rotation: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<ellipse cx="{:.2}" cy="{:.2}" rx="{:.2}" ry="{:.2}" "#,
            center.x, center.y, radii.x, radii.y
        );
        // A rotated ellipse is covered by the square around its larger semi-axis.
        self.apply_fill_stroke(
            &mut el,
            style,
            square_bbox(center, radii.x.abs().max(radii.y.abs())),
            ctx,
        );
        // Local rotation about the centre, then the accumulated transform.
        let tf = if rotation != 0.0 {
            self.tf_attr_rotated(ctx, rotation.to_degrees(), center.x, center.y)
        } else {
            self.tf_attr(ctx)
        };
        el.push_str(&tf);
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_rounded_rect(
        &mut self,
        rect: Rect,
        radius: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        // Consistent with the PNG backend: derive non-negative width/height from the geometry
        // bounds (a Rect may have min > max).
        let (x, y) = (
            rect.min_x().min(rect.max_x()),
            rect.min_y().min(rect.max_y()),
        );
        let w = (rect.max_x() - rect.min_x()).abs();
        let h = (rect.max_y() - rect.min_y()).abs();
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" rx="{:.2}" "#,
            x, y, w, h, radius
        );
        self.apply_fill_stroke(&mut el, style, Rect::new(x, y, x + w, y + h), ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_line(&mut self, start: Point, end: Point, style: &Stroke, ctx: &DrawCtx) {
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<line x1="{:.2}" y1="{:.2}" x2="{:.2}" y2="{:.2}" "#,
            start.x, start.y, end.x, end.y
        );
        self.apply_stroke_only(&mut el, style, ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
    }

    fn draw_polyline(&mut self, points: &[Point], style: &Stroke, ctx: &DrawCtx) {
        let pts: Vec<String> = points
            .iter()
            .map(|p| format!("{:.2},{:.2}", p.x, p.y))
            .collect();
        let mut el = String::new();
        let _ = write!(el, r#"<polyline points="{}" "#, pts.join(" "));
        self.apply_stroke_only(&mut el, style, ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
    }

    fn draw_polygon(&mut self, points: &[Point], style: &FillStrokeStyle, ctx: &DrawCtx) {
        let pts: Vec<String> = points
            .iter()
            .map(|p| format!("{:.2},{:.2}", p.x, p.y))
            .collect();
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(el, r#"<polygon points="{}" "#, pts.join(" "));
        self.apply_fill_stroke(&mut el, style, points_bbox(points), ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_arc(
        &mut self,
        center: Point,
        radii: Vec2,
        start_angle: f64,
        sweep_angle: f64,
        style: &Stroke,
        ctx: &DrawCtx,
    ) {
        let d = arc_path_d(center, radii, start_angle, sweep_angle, false);
        let mut el = String::new();
        let _ = write!(el, r#"<path d="{}" "#, d);
        self.apply_stroke_only(&mut el, style, ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
    }

    fn draw_pie(
        &mut self,
        center: Point,
        radius: f64,
        start_angle: f64,
        sweep_angle: f64,
        style: &FillStrokeStyle,
        ctx: &DrawCtx,
    ) {
        let d = arc_path_d(
            center,
            Vec2::new(radius, radius),
            start_angle,
            sweep_angle,
            true,
        );
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(el, r#"<path d="{}" "#, d);
        self.apply_fill_stroke(&mut el, style, square_bbox(center, radius), ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_path(
        &mut self,
        path: &kurbo::BezPath,
        style: &FillStrokeStyle,
        closed: bool,
        ctx: &DrawCtx,
    ) {
        let d = if closed {
            let mut p = path.clone();
            p.close_path();
            p.to_svg()
        } else {
            path.to_svg()
        };
        let opened = self.begin_blend(style);
        let mut el = String::new();
        let _ = write!(el, r#"<path d="{}" "#, d);
        self.apply_fill_stroke(&mut el, style, path.bounding_box(), ctx);
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
        self.end_blend(opened);
    }

    fn draw_gradient_path(
        &mut self,
        path: &kurbo::BezPath,
        gradient: &LinearGradient,
        stroke: Option<&Stroke>,
        ctx: &DrawCtx,
    ) {
        let mut p = path.clone();
        p.close_path();
        let d = p.to_svg();
        let fill = self.linear_gradient_fill(gradient, ctx);
        let mut el = String::new();
        let _ = write!(el, r#"<path d="{d}""#);
        el.push_str(&fill);
        if let Some(s) = stroke {
            self.append_stroke(&mut el, s, ctx);
        }
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
    }

    fn draw_text(
        &mut self,
        spans: &[crate::text::RichSpan],
        position: Point,
        style: &TextStyle,
        layout: Option<&crate::text::TextLayout>,
        ctx: &DrawCtx,
    ) {
        // SVG uses a native <text> element, typeset by the browser; layout is used only for the
        // background rectangle's exact dimensions. Plain text is derived by concatenating spans,
        // keeping glyph content consistent with the vello backend.
        let content = spans.iter().map(|s| s.text.as_str()).collect::<String>();
        // A pre-laid-out layout provides the text block's exact dimensions.
        //
        // `Element::text` / `Element::rich_text` typeset eagerly, so the normal path always has
        // one. The `None` branch is only a fallback for a hand-built
        // `Element::Text { layout: None }` and is a **coarse `font_size`-based approximation** —
        // it can overshoot the block width by ~20%, so do not rely on it for background rects.
        let metrics = layout.map(crate::text::layout_metrics);
        // Anchor: text-anchor (horizontal, maps to align) + dominant-baseline (vertical, maps to
        // baseline).
        let anchor = match style.align {
            crate::text::TextAlign::Left | crate::text::TextAlign::Justify => "start",
            crate::text::TextAlign::Center => "middle",
            crate::text::TextAlign::Right => "end",
        };
        // SVG's dominant-baseline has no "top"/"bottom" values; we uniformly convert to
        // alphabetic-baseline coordinates so browser typesetting matches the canvas fillText
        // semantics of the vello/parley backend. position.y is the anchor (its meaning decided by
        // baseline); first compute the text-block top, then derive the alphabetic baseline.
        let (anchor_offset, alphabetic_baseline) = match &metrics {
            Some(m) => (style.baseline.anchor_offset(m), m.alphabetic_baseline),
            None => {
                let ab = style.font_size * 0.85;
                let off = match style.baseline {
                    crate::text::TextBaseline::Top => 0.0,
                    crate::text::TextBaseline::Hanging => style.font_size * 0.75,
                    crate::text::TextBaseline::Middle => style.font_size * 0.5,
                    crate::text::TextBaseline::Alphabetic => ab,
                    crate::text::TextBaseline::Ideographic => style.font_size * 0.9,
                    crate::text::TextBaseline::Bottom => style.font_size * 1.3,
                };
                (off, ab)
            }
        };
        let block_top_y = position.y - anchor_offset;
        let alphabetic_y = block_top_y + alphabetic_baseline;
        let baseline = "alphabetic";
        let fstyle = match style.font_style {
            crate::text::FontStyle::Normal => "normal",
            crate::text::FontStyle::Italic => "italic",
            crate::text::FontStyle::Oblique => "oblique",
        };
        // Transform: this element's own rotation about the anchor, then the accumulated transform.
        let rot = if style.rotation != 0.0 {
            self.tf_attr_rotated(ctx, style.rotation.to_degrees(), position.x, position.y)
        } else {
            self.tf_attr(ctx)
        };
        let lh = match style.line_height {
            Some(h) => format!(r#" style="line-height:{:.2}""#, h),
            None => String::new(),
        };
        // Optional typographic attributes: font width (font-stretch), letter spacing
        // (letter-spacing), text decoration (underline / line-through, output per the style's
        // block-level defaults).
        let fwidth = if style.font_width != crate::text::FontWidth::Normal {
            format!(
                r#" font-stretch="{:.0}%""#,
                style.font_width.ratio() * 100.0
            )
        } else {
            String::new()
        };
        let letter = if style.letter_spacing != 0.0 {
            format!(r#" letter-spacing="{:.2}""#, style.letter_spacing)
        } else {
            String::new()
        };
        let decoration: Vec<&str> = match (style.underline, style.strikethrough) {
            (true, true) => vec!["underline", "line-through"],
            (true, false) => vec!["underline"],
            (false, true) => vec!["line-through"],
            (false, false) => vec![],
        };
        let deco = if decoration.is_empty() {
            String::new()
        } else {
            format!(r#" text-decoration="{}""#, decoration.join(" "))
        };
        // Baseline shift (superscript / subscript): positive baseline-shift = up (superscript),
        // negative = down (subscript).
        let bshift = if style.baseline_shift != 0.0 {
            format!(r#" baseline-shift="{:.2}px""#, -style.baseline_shift)
        } else {
            String::new()
        };
        // Text background (inline highlight): prefer the pre-laid-out layout's exact width/height;
        // fall back to an approximation without layout. Drawn through the regular rect path so
        // the accumulated transform is applied exactly once.
        if let Some(bg) = style.background_color {
            let (w, h) = match &metrics {
                Some(m) => (m.width, m.height),
                None => {
                    let avg_w = style.font_size * 0.6;
                    (
                        (content.chars().count() as f64 * avg_w).max(avg_w),
                        style.font_size * 1.3,
                    )
                }
            };
            let rx = position.x;
            let ry = block_top_y - style.baseline_shift;
            // For right alignment, the background extends leftward.
            let bx = match style.align {
                crate::text::TextAlign::Right => rx - w,
                crate::text::TextAlign::Center => rx - w / 2.0,
                crate::text::TextAlign::Left | crate::text::TextAlign::Justify => rx,
            };
            self.draw_rect(
                Rect::new(bx, ry, bx + w, ry + h),
                &crate::scene::FillStrokeStyle::fill(bg),
                ctx,
            );
        }
        let mut el = String::new();
        let _ = write!(
            el,
            r#"<text x="{:.2}" y="{:.2}" text-anchor="{}" dominant-baseline="{}" font-family="{}" font-size="{:.2}" font-style="{}" font-weight="{:.0}""#,
            position.x,
            alphabetic_y,
            anchor,
            baseline,
            escape_attr(&style.font_family_css()),
            style.font_size,
            fstyle,
            style.font_weight.value(),
        );
        el.push_str(&self.color_attr("fill", style.color, ctx));
        el.push_str(&fwidth);
        el.push_str(&letter);
        el.push_str(&deco);
        el.push_str(&lh);
        el.push_str(&rot);
        el.push_str(&bshift);
        el.push('>');
        if spans.len() > 1 || content.contains('\n') {
            // Rich text: emit one line-`<tspan>` per physical line and one style-`<tspan>`
            // per span fragment, so per-span color / size / weight / family and explicit
            // `\n` breaks survive (a single flat `<text>` cannot express them).
            let body = self.rich_text_tspans(spans, position.x, style, metrics.as_ref(), ctx);
            el.push_str(&body);
        } else {
            // Single span without line breaks: keep the flat text output (no tspan).
            el.push_str(&escape_text(&content));
        }
        el.push_str("</text>\n");
        self.buf.push_str(&el);
    }

    fn draw_image(&mut self, image: &crate::SceneImage, frame: Rect, opacity: f64, ctx: &DrawCtx) {
        // Bitmap → PNG encode → data: URI (base64), output as <image>, the browser decodes it
        // and applies object-fit.
        let data_uri = self.image_data_uri(&image.pixmap);
        let op = if (opacity - 1.0).abs() > 1e-6 {
            format!(r#" opacity="{:.3}""#, opacity)
        } else {
            String::new()
        };
        // preserveAspectRatio controls object-fit; x/y/width/height are the display frame.
        // None: no scaling, place at the frame's top-left at original pixel size.
        let (w, h) = match image.object_fit {
            crate::ObjectFit::None => (image.pixmap.width() as f64, image.pixmap.height() as f64),
            _ => (frame.width(), frame.height()),
        };
        // The browser does the resampling; `image-rendering` is the only lever available, and it
        // is only a hint (`Bilinear` = the default, so nothing is emitted).
        let rendering = match image.quality {
            crate::scene::ImageQuality::Nearest => r#" image-rendering="pixelated""#,
            crate::scene::ImageQuality::Bilinear => "",
            crate::scene::ImageQuality::Bicubic => r#" image-rendering="high-quality""#,
        };
        let (x, y) = (frame.min_x(), frame.min_y());
        // A tile is a `<pattern>` holding one copy at natural pixel size (anchored at the frame
        // origin) plus a rect covering the frame — the rect clips the overflow.
        if image.object_fit == crate::ObjectFit::Tile {
            let id = self.image_id;
            self.image_id += 1;
            let (iw, ih) = (image.pixmap.width() as f64, image.pixmap.height() as f64);
            let (tw, th) = (frame.width(), frame.height());
            let _ = write!(
                self.buf,
                r#"<defs><pattern id="img{id}" patternUnits="userSpaceOnUse" x="{x:.2}" y="{y:.2}" width="{iw:.2}" height="{ih:.2}"><image x="0" y="0" width="{iw:.2}" height="{ih:.2}" href="{data_uri}" preserveAspectRatio="none"{rendering}/></pattern></defs>"#
            );
            let mut el = format!(
                r#"<rect x="{x:.2}" y="{y:.2}" width="{tw:.2}" height="{th:.2}" fill="url(#img{id})"{op}"#
            );
            el.push_str(&self.tf_attr(ctx));
            el.push_str("/>\n");
            self.buf.push_str(&el);
            return;
        }
        let mut el = format!(
            r#"<image x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" href="{}" preserveAspectRatio="{}"{op}{rendering}"#,
            frame.min_x(),
            frame.min_y(),
            w,
            h,
            data_uri,
            image.preserve_aspect_ratio(),
        );
        el.push_str(&self.tf_attr(ctx));
        el.push_str("/>\n");
        self.buf.push_str(&el);
    }

    fn push_composite(&mut self, composite: &Composite<'_>, ctx: &DrawCtx) {
        // 外层 → 内层的嵌套顺序与旧实现一致：clip → filter → opacity → blend → mask → name。
        // 所有属性都来自同一个 `Composite`，`pop_composite` 用同一份描述逆序收尾，所以不可能
        // 漏关或多关。
        if let Some(clip) = composite.clip {
            let id = self.clip_id;
            self.clip_id += 1;
            // Map a Clip to a native SVG element inside <clipPath>. The shape lives in the node's
            // local user space, so it carries the accumulated transform itself.
            let tf = self.tf_attr(ctx);
            let inner = match clip {
                crate::scene::Clip::Rect(rect) => format!(
                    r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}"{}/>"#,
                    rect.min_x(),
                    rect.min_y(),
                    rect.width(),
                    rect.height(),
                    tf
                ),
                crate::scene::Clip::RoundedRect { rect, radius } => format!(
                    r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" rx="{:.2}"{}/>"#,
                    rect.min_x(),
                    rect.min_y(),
                    rect.width(),
                    rect.height(),
                    radius,
                    tf
                ),
                crate::scene::Clip::Circle { center, radius } => format!(
                    r#"<circle cx="{:.2}" cy="{:.2}" r="{:.2}"{}/>"#,
                    center.x, center.y, radius, tf
                ),
                crate::scene::Clip::Ellipse {
                    center,
                    radii,
                    rotation,
                } => {
                    let tf = if *rotation != 0.0 {
                        self.tf_attr_rotated(ctx, rotation.to_degrees(), center.x, center.y)
                    } else {
                        tf
                    };
                    format!(
                        r#"<ellipse cx="{:.2}" cy="{:.2}" rx="{:.2}" ry="{:.2}"{}/>"#,
                        center.x, center.y, radii.x, radii.y, tf
                    )
                }
                crate::scene::Clip::Path(path) => {
                    format!(r#"<path d="{}"{} />"#, path.to_svg(), tf)
                }
            };
            let defs = format!(
                r#"<defs><clipPath id="clip{}">{}</clipPath></defs>"#,
                id, inner
            );
            self.buf.push_str(&defs);
            let _ = write!(self.buf, r#"<g clip-path="url(#clip{})">"#, id);
        }
        if let Some(filter) = composite.filter {
            let id = self.filter_id;
            self.filter_id += 1;
            let prim = match filter {
                crate::scene::Filter::Blur { std_dev } => {
                    format!(r#"<feGaussianBlur stdDeviation="{std_dev:.2}"/>"#)
                }
                crate::scene::Filter::DropShadow {
                    dx,
                    dy,
                    std_dev,
                    color,
                } => {
                    let op = if color.a == 255 {
                        String::new()
                    } else {
                        format!(r#" flood-opacity="{:.3}""#, color.a as f64 / 255.0)
                    };
                    format!(
                        r##"<feDropShadow dx="{dx:.2}" dy="{dy:.2}" stdDeviation="{std_dev:.2}" flood-color="#{:02x}{:02x}{:02x}"{op}/>"##,
                        color.r, color.g, color.b
                    )
                }
            };
            // Generous filter region: the default -10%/120% of the bbox would clip blur / shadow.
            let defs = format!(
                r#"<defs><filter id="filter{id}" x="-50%" y="-50%" width="200%" height="200%" filterUnits="objectBoundingBox">{prim}</filter></defs>"#
            );
            self.buf.push_str(&defs);
            let _ = write!(self.buf, r#"<g filter="url(#filter{id})">"#);
        }
        if composite.opacity != 1.0 {
            let _ = write!(self.buf, r#"<g opacity="{:.3}">"#, composite.opacity);
        }
        // Porter-Duff ops have no `mix-blend-mode` equivalent: emit a plain group so the pair
        // stays balanced (the op is raster-only; SVG degrades to `Normal`).
        if !composite.blend_mode.is_normal() {
            match composite.blend_mode.css_keyword() {
                Some(kw) => {
                    let _ = write!(self.buf, r#"<g style="mix-blend-mode:{kw}">"#);
                }
                None => self.buf.push_str("<g>"),
            }
        }
        if let Some(mask) = composite.mask {
            let id = self.mask_id;
            self.mask_id += 1;
            let d = mask.shape.to_bezpath().to_svg();
            // `mask_fill_attr` may push gradient `<defs>` into `buf`; `d` is already materialised,
            // so the mask `<defs>` below is emitted after them (SVG allows multiple `<defs>`).
            let fill_attr = self.mask_fill_attr(&mask.fill);
            // `mask-type="alpha"` 是关键：SVG `<mask>` 默认按 **luminance** 取值，而 IR 合同
            // （`scene::Mask`）与 vello 端（`Mask::new_alpha`）都是 **alpha** 遮罩——不声明的话
            // 不透明黑遮罩在 SVG 端亮度为 0（全隐藏）、vello 端 alpha=255（全显示）。
            let tf = self.tf_attr(ctx);
            let defs = format!(
                r#"<defs><mask id="mask{id}" mask-type="alpha" maskContentUnits="userSpaceOnUse"><path d="{d}"{fill_attr}{tf}/></mask></defs>"#
            );
            self.buf.push_str(&defs);
            let _ = write!(self.buf, r#"<g mask="url(#mask{id})">"#);
        }
        if let Some(name) = composite.name {
            let _ = write!(self.buf, r#"<g id="{}">"#, escape_attr(name));
        }
    }

    fn pop_composite(&mut self, composite: &Composite<'_>, _ctx: &DrawCtx) {
        // 逆序收尾，字段与 `push_composite` 一一对应。
        if composite.name.is_some() {
            self.buf.push_str("</g>");
        }
        if composite.mask.is_some() {
            self.buf.push_str("</g>");
        }
        if !composite.blend_mode.is_normal() {
            self.buf.push_str("</g>");
        }
        if composite.opacity != 1.0 {
            self.buf.push_str("</g>");
        }
        if composite.filter.is_some() {
            self.buf.push_str("</g>");
        }
        if composite.clip.is_some() {
            self.buf.push_str("</g>");
        }
    }
}

impl SvgRenderer {
    /// 打开逐图元混合组（见 [`crate::scene::FillStrokeStyle::blend`]），返回是否需要收尾。
    ///
    /// SVG 里 `mix-blend-mode` 是元素的属性，而没有 `FillStrokeStyle` 对应的"形状属性"，
    /// 因此把该图元包进一个 `<g>`：一个 `<g>` + 一个元素 = 对单个元素应用 CSS 混合，
    /// 与栅格端的逐笔混合等价。Porter-Duff 算子无 CSS 等价物，退化为 `Normal`（不包裹）。
    fn begin_blend(&mut self, style: &FillStrokeStyle) -> bool {
        match style.effective_blend().and_then(BlendMode::css_keyword) {
            Some(kw) => {
                let _ = write!(self.buf, r#"<g style="mix-blend-mode:{kw}">"#);
                true
            }
            None => false,
        }
    }

    /// 关闭 [`SvgRenderer::begin_blend`] 打开的组。
    fn end_blend(&mut self, opened: bool) {
        if opened {
            self.buf.push_str("</g>");
        }
    }

    /// ` transform="matrix(…)"` —— 累积变换按元素写出；identity 时**不输出**，让零变换场景
    /// 的字节与旧输出保持一致。
    fn tf_attr(&self, ctx: &DrawCtx) -> String {
        let t = &ctx.transform;
        if *t == Transform::IDENTITY {
            String::new()
        } else {
            format!(
                r#" transform="matrix({:.6} {:.6} {:.6} {:.6} {:.6} {:.6})""#,
                t.a, t.b, t.c, t.d, t.e, t.f
            )
        }
    }

    /// 同上，但在局部坐标里先应用一次绕 `(cx, cy)` 的旋转（椭圆 / 文本等自带旋转的图元）。
    fn tf_attr_rotated(&self, ctx: &DrawCtx, deg: f64, cx: f64, cy: f64) -> String {
        let t = &ctx.transform;
        if *t == Transform::IDENTITY {
            format!(r#" transform="rotate({deg:.2} {cx:.2} {cy:.2})""#)
        } else {
            format!(
                r#" transform="rotate({deg:.2} {cx:.2} {cy:.2}) matrix({:.6} {:.6} {:.6} {:.6} {:.6} {:.6})""#,
                t.a, t.b, t.c, t.d, t.e, t.f
            )
        }
    }

    /// Append the shape-rendering hint when the active scope turns anti-aliasing off.
    fn append_antialias_hint(&self, el: &mut String, ctx: &DrawCtx) {
        if !ctx.antialias {
            el.push_str(r#" shape-rendering="crispEdges""#);
        }
    }

    /// A colour attribute fragment with the accumulated colour matrix baked into `c`.
    fn color_attr(&self, prefix: &str, c: Color, ctx: &DrawCtx) -> String {
        color_attr_str(prefix, ctx.paint_color(c))
    }

    /// A ` fill="…"` attribute for mask content (same emission as a normal fill).
    ///
    /// Two deviations, both deliberate: a sketch fill uses its flat pen colour (a mask only reads
    /// the paint's *alpha*, and a `<pattern>` would make the mask depend on the tile phase), and a
    /// sweep gradient degrades to the colour at the middle of its ramp (wedge geometry is a poor
    /// fit for a `<mask>`). A mask's paint is *scope machinery*: never colour-filtered.
    fn mask_fill_attr(&mut self, fill: &Fill) -> String {
        match fill {
            Fill::Sketch(sf) => color_attr_str("fill", sf.color),
            Fill::SweepGradient(g) => {
                color_attr_str("fill", g.sample(0.5 * (g.start_angle + g.end_angle)))
            }
            other => self.fill_attr(other, &DrawCtx::IDENTITY),
        }
    }

    fn apply_fill_stroke(
        &mut self,
        el: &mut String,
        style: &FillStrokeStyle,
        bbox: Rect,
        ctx: &DrawCtx,
    ) {
        match &style.fill {
            // A sweep gradient has no SVG paint: bake it into clipped wedges *before* the shape and
            // leave the shape itself unfilled (its stroke, if any, is drawn on top).
            Some(Fill::SweepGradient(g)) => {
                self.emit_sweep_overlay(el, g, bbox, ctx);
                let _ = write!(el, r#" fill="none""#);
            }
            Some(fill) => {
                let attr = self.fill_attr(fill, ctx);
                el.push_str(&attr);
            }
            None => {
                let _ = write!(el, r#" fill="none""#);
            }
        }
        if let Some(s) = &style.stroke {
            self.append_stroke(el, s, ctx);
        }
        self.append_antialias_hint(el, ctx);
    }

    /// Emit a `<linearGradient>` `<defs>` into `buf` and return the matching ` fill="url(#…)"`.
    fn linear_gradient_fill(&mut self, g: &LinearGradient, ctx: &DrawCtx) -> String {
        let gid = self.next_gradient_id();
        let matrix = ctx.color_matrix;
        let stops: String = g.stops.iter().map(|s| stop_svg(s, matrix)).collect();
        let defs = format!(
            r#"<defs><linearGradient id="grad{gid}" gradientUnits="userSpaceOnUse" x1="{:.2}" y1="{:.2}" x2="{:.2}" y2="{:.2}"{}>{stops}</linearGradient></defs>"#,
            g.start.x,
            g.start.y,
            g.end.x,
            g.end.y,
            spread_attr(g.spread),
        );
        self.buf.push_str(&defs);
        format!(r#" fill="url(#grad{gid})""#)
    }

    /// A ` fill="…"` attribute for `fill`, emitting gradient / pattern `<defs>` into `buf` as
    /// needed.
    ///
    /// Sweep gradients are **not** painted here — SVG (and the browsers) have no conic paint. See
    /// [`SvgRenderer::emit_sweep_overlay`], which bakes the ramp into clipped geometry and returns
    /// `fill="none"`.
    fn fill_attr(&mut self, fill: &Fill, ctx: &DrawCtx) -> String {
        let matrix = ctx.color_matrix;
        match fill {
            Fill::Solid(c) => color_attr_str("fill", matrix.apply(*c)),
            Fill::Sketch(sf) => {
                let pid = self.sketch_pattern(sf, ctx);
                format!(r#" fill="url(#sk{pid})""#)
            }
            Fill::LinearGradient(g) => self.linear_gradient_fill(g, ctx),
            Fill::RadialGradient(g) => {
                let gid = self.next_gradient_id();
                let stops: String = g.stops.iter().map(|s| stop_svg(s, matrix)).collect();
                let defs = format!(
                    r#"<defs><radialGradient id="grad{gid}" gradientUnits="userSpaceOnUse" cx="{:.2}" cy="{:.2}" r="{:.2}"{}>{stops}</radialGradient></defs>"#,
                    g.center.x,
                    g.center.y,
                    g.radius,
                    spread_attr(g.spread),
                );
                self.buf.push_str(&defs);
                format!(r#" fill="url(#grad{gid})""#)
            }
            // Handled by the caller (see `apply_fill_stroke`).
            Fill::SweepGradient(_) => r#" fill="none""#.to_string(),
            Fill::Image(f) => {
                // One `<pattern>` per fill: the bitmap is stretched into the tile cell and the
                // pattern repeats it across the shape.
                let id = self.image_id;
                self.image_id += 1;
                let data_uri = self.image_data_uri(&f.image);
                let (x, y) = (f.tile.min_x(), f.tile.min_y());
                let (w, h) = (f.tile.width(), f.tile.height());
                let defs = format!(
                    r#"<defs><pattern id="img{id}" patternUnits="userSpaceOnUse" x="{x:.2}" y="{y:.2}" width="{w:.2}" height="{h:.2}"><image x="0" y="0" width="{w:.2}" height="{h:.2}" href="{data_uri}" preserveAspectRatio="none"/></pattern></defs>"#
                );
                self.buf.push_str(&defs);
                format!(r#" fill="url(#img{id})""#)
            }
        }
    }

    /// Approximate a sweep (conic) gradient with clipped pie wedges.
    ///
    /// SVG has no conic paint, so the ramp is **baked into geometry**: the shape's own markup
    /// (`shape`) becomes a `<clipPath>`, and `SWEEP_WEDGES` solid wedges — one per sector,
    /// sampled at the sector's mid angle with the spread applied — are painted inside it.
    /// `bbox` is the shape's bounds and only has to give a radius that reaches the farthest
    /// corner; the clip trims everything outside the shape.
    ///
    /// `shape` is **transform-free** when the caller had not appended one yet: the clip is defined
    /// in the element's local user space, and the wedge group carries the accumulated transform,
    /// so geometry and clip stay in the same space.
    fn emit_sweep_overlay(&mut self, shape: &str, g: &SweepGradient, bbox: Rect, ctx: &DrawCtx) {
        let cid = self.next_gradient_id();
        let _ = write!(
            self.buf,
            r#"<defs><clipPath id="swc{cid}">{shape}/></clipPath></defs>"#
        );
        let _ = write!(self.buf, r#"<g clip-path="url(#swc{cid})""#);
        let t = &ctx.transform;
        if *t != Transform::IDENTITY {
            let _ = write!(
                self.buf,
                r#" transform="matrix({:.6} {:.6} {:.6} {:.6} {:.6} {:.6})""#,
                t.a, t.b, t.c, t.d, t.e, t.f
            );
        }
        self.buf.push('>');
        let (cx, cy) = (g.center.x, g.center.y);
        // Farthest bbox corner from the centre; never below 1pt so a degenerate box still paints.
        let x0 = bbox.min_x().min(bbox.max_x());
        let x1 = bbox.min_x().max(bbox.max_x());
        let y0 = bbox.min_y().min(bbox.max_y());
        let y1 = bbox.min_y().max(bbox.max_y());
        let r = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            .iter()
            .map(|&(x, y)| (x - cx).hypot(y - cy))
            .fold(1.0_f64, f64::max);
        // A whole turn is always painted (the ramp's `spread` decides what the angles outside
        // `start_angle..end_angle` look like), so `Pad` clamps and `Repeat` / `Reflect` tile.
        let step = std::f64::consts::TAU / SWEEP_WEDGES as f64;
        let large = u8::from(step > std::f64::consts::PI);
        let matrix = ctx.color_matrix;
        for i in 0..SWEEP_WEDGES {
            let a0 = g.start_angle + step * i as f64;
            let a1 = a0 + step;
            // Sample at the wedge's angle **mod 2π**: the raster backend evaluates the ramp at the
            // per-pixel unit angle in `[0, 2π)`, so a partial ramp's out-of-range behaviour is
            // decided by the *wrapped* position — angles just below `start_angle` take the start
            // colour (Pad) / mirrored colours (Reflect), while only angles past `end_angle` (but
            // before a full turn) take the end colour. Sampling the unwrapped angle instead would
            // paint the whole `[end_angle, start_angle)` gap with the end colour, creating a
            // visible seam mismatch against vello whenever `start_angle ≠ 0`.
            let mid = (0.5 * (a0 + a1)).rem_euclid(std::f64::consts::TAU);
            let color = matrix.apply(g.sample(mid));
            let (p0x, p0y) = (cx + r * a0.cos(), cy + r * a0.sin());
            let (p1x, p1y) = (cx + r * a1.cos(), cy + r * a1.sin());
            let fill = color_attr_str("fill", color);
            let _ = write!(
                self.buf,
                r#"<path d="M {cx:.2} {cy:.2} L {p0x:.2} {p0y:.2} A {r:.2} {r:.2} 0 {large} 1 {p1x:.2} {p1y:.2} Z"{fill}/>"#
            );
        }
        self.buf.push_str("</g>");
    }

    /// Emit (or reuse) the `<pattern>` for a hand-drawn fill, returning its numeric id.
    ///
    /// Two things make this work:
    /// - **The tile is axis-aligned; the angle lives in `patternTransform`.** Drawing the
    ///   diagonal inside the tile leaves visible seams at every tile edge for most angles, while
    ///   rotating a tile that contains a plain vertical line tiles seamlessly at *any* angle.
    /// - **Content is inset by half the stroke weight.** A pattern tile clips at its edges, so a
    ///   line sitting exactly at `x = 0` would survive at half weight with a matching gap in the
    ///   neighbour tile.
    ///
    /// The pool is keyed by the whole [`SketchFill`] (colour, style, angle, gap, weight) **and the
    /// active colour matrix** — the tile's ink is baked with it — so N identical shapes still cost
    /// exactly one `<pattern>`.
    fn sketch_pattern(&mut self, sf: &SketchFill, ctx: &DrawCtx) -> usize {
        let matrix = ctx.color_matrix;
        if let Some(id) = self
            .patterns
            .iter()
            .position(|(f, m)| f == sf && *m == matrix)
        {
            return id;
        }
        let id = self.patterns.len();
        self.patterns.push((sf.clone(), matrix));

        let gap = sf.gap();
        let w = sf.weight();
        let inset = (w * 0.5).min(gap * 0.25);
        let a = inset;
        let b = gap - inset;
        let mid = gap * 0.5;
        // cross-hatch = two orthogonal families; rotating a "vertical + horizontal" tile by
        // angle+45 yields exactly {angle-45, angle+45}, i.e. rough.js' cross-hatch.
        let angle = match sf.style {
            SketchFillStyle::CrossHatch => sf.angle + 45.0,
            _ => sf.angle,
        };
        let content = match sf.style {
            SketchFillStyle::Hachure => format!(
                r#"<line x1="{mid:.2}" y1="0" x2="{mid:.2}" y2="{gap:.2}"{stroke} stroke-width="{w:.2}"/>"#,
                stroke = color_attr_str("stroke", matrix.apply(sf.color))
            ),
            SketchFillStyle::CrossHatch => format!(
                r#"<line x1="{mid:.2}" y1="0" x2="{mid:.2}" y2="{gap:.2}"{stroke} stroke-width="{w:.2}"/><line x1="0" y1="{mid:.2}" x2="{gap:.2}" y2="{mid:.2}"{stroke} stroke-width="{w:.2}"/>"#,
                stroke = color_attr_str("stroke", matrix.apply(sf.color))
            ),
            SketchFillStyle::Zigzag => format!(
                r#"<polyline fill="none" points="{a:.2},0 {b:.2},{q:.2} {a:.2},{m:.2} {b:.2},{t:.2} {a:.2},{gap:.2}"{stroke} stroke-width="{w:.2}"/>"#,
                q = gap * 0.25,
                m = gap * 0.5,
                t = gap * 0.75,
                stroke = color_attr_str("stroke", matrix.apply(sf.color))
            ),
            SketchFillStyle::Dots => format!(
                r#"<circle cx="{mid:.2}" cy="{mid:.2}" r="{r:.2}"{fill}/>"#,
                r = crate::sketch::fill::dot_radius(sf),
                fill = color_attr_str("fill", matrix.apply(sf.color))
            ),
        };
        let defs = format!(
            r#"<defs><pattern id="sk{id}" width="{gap:.2}" height="{gap:.2}" patternUnits="userSpaceOnUse" patternTransform="rotate({angle:.2})">{content}</pattern></defs>"#
        );
        self.buf.push_str(&defs);
        id
    }

    fn apply_stroke_only(&mut self, el: &mut String, style: &Stroke, ctx: &DrawCtx) {
        // SVG shapes default to a black fill; stroke-only elements must explicitly turn off the
        // fill, otherwise the browser would fill the polyline/arc area black.
        let _ = write!(el, r#" fill="none""#);
        self.append_stroke(el, style, ctx);
        self.append_antialias_hint(el, ctx);
    }

    fn append_stroke(&self, el: &mut String, s: &Stroke, ctx: &DrawCtx) {
        el.push_str(&self.color_attr("stroke", s.color, ctx));
        let _ = write!(
            el,
            r#" stroke-width="{:.2}" stroke-miterlimit="{:.2}""#,
            s.width, s.miter_limit
        );
        let cap = match s.line_cap {
            LineCap::Butt => "butt",
            LineCap::Round => "round",
            LineCap::Square => "square",
        };
        let join = match s.line_join {
            LineJoin::Miter => "miter",
            LineJoin::Round => "round",
            LineJoin::Bevel => "bevel",
        };
        let _ = write!(
            el,
            r#" stroke-linecap="{}" stroke-linejoin="{}""#,
            cap, join
        );
        if !s.dash_array.is_empty() {
            let da = s
                .dash_array
                .iter()
                .map(|d| format!("{:.2}", d))
                .collect::<Vec<_>>()
                .join(",");
            let _ = write!(el, r#" stroke-dasharray="{}""#, da);
            if s.dash_offset != 0.0 {
                let _ = write!(el, r#" stroke-dashoffset="{:.2}""#, s.dash_offset);
            }
        }
    }

    /// Rich-text `<tspan>` body: one line-`<tspan>` per physical line, plus one style-`<tspan>`
    /// per span fragment inside each line.
    ///
    /// Multi-span colors / sizes / weights / families and explicit `\n` breaks are preserved,
    /// which a single flat `<text>` cannot express. Fragments that match the block style carry
    /// no attributes and inherit the outer `<text>`. Returns an empty string when there is no
    /// text to lay out.
    fn rich_text_tspans(
        &self,
        spans: &[crate::text::RichSpan],
        x: f64,
        base: &TextStyle,
        metrics: Option<&crate::text::TextMetrics>,
        ctx: &DrawCtx,
    ) -> String {
        // 行距：显式 line_height > 布局首行行高 > 1.2×font-size。
        let line_h = base.line_height.unwrap_or_else(|| {
            metrics
                .filter(|m| m.line_height > 0.0)
                .map_or(base.font_size * 1.2, |m| m.line_height)
        });
        // 切行：`\n` 是换行；同一行内的片段保持各自的样式。空行保留以维持行距。
        let mut lines: Vec<Vec<(&str, &TextStyle)>> = vec![Vec::new()];
        for span in spans {
            for (i, seg) in span.text.split('\n').enumerate() {
                if i > 0 {
                    lines.push(Vec::new());
                }
                lines
                    .last_mut()
                    .expect("lines starts with one empty line")
                    .push((seg, &span.style));
            }
        }
        // 文本末尾的换行不产生额外空行（与 parley 一致）。
        while lines.len() > 1 && lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let mut out = String::new();
        for (i, segs) in lines.iter().enumerate() {
            let dy = if i == 0 { 0.0 } else { line_h };
            let _ = write!(out, r#"<tspan x="{:.2}" dy="{:.2}">"#, x, dy);
            if segs.is_empty() {
                // 显式空行：零宽占位符保住行高（空 tspan 会被浏览器折叠）。
                out.push_str("&#8203;");
            } else {
                for (text, span_style) in segs {
                    let _ = write!(
                        out,
                        "<tspan{}>",
                        self.rich_span_attrs(span_style, base, ctx)
                    );
                    out.push_str(&escape_text(text));
                    out.push_str("</tspan>");
                }
            }
            out.push_str("</tspan>");
        }
        out
    }

    /// Per-span typographic attribute overrides relative to the block style. Empty when the
    /// span matches the block (it then inherits the outer `<text>` attributes).
    fn rich_span_attrs(&self, span: &TextStyle, base: &TextStyle, ctx: &DrawCtx) -> String {
        let mut attrs = String::new();
        if span.font_family != base.font_family {
            let _ = write!(
                attrs,
                r#" font-family="{}""#,
                escape_attr(&span.font_family_css())
            );
        }
        if (span.font_size - base.font_size).abs() > f64::EPSILON {
            let _ = write!(attrs, r#" font-size="{:.2}""#, span.font_size);
        }
        if span.color != base.color {
            attrs.push_str(&self.color_attr("fill", span.color, ctx));
        }
        if span.font_weight != base.font_weight {
            let _ = write!(attrs, r#" font-weight="{:.0}""#, span.font_weight.value());
        }
        if span.font_style != base.font_style {
            let f = match span.font_style {
                crate::text::FontStyle::Normal => "normal",
                crate::text::FontStyle::Italic => "italic",
                crate::text::FontStyle::Oblique => "oblique",
            };
            let _ = write!(attrs, r#" font-style="{f}""#);
        }
        if span.font_width != base.font_width {
            let _ = write!(
                attrs,
                r#" font-stretch="{:.0}%""#,
                span.font_width.ratio() * 100.0
            );
        }
        if span.letter_spacing != base.letter_spacing {
            let _ = write!(attrs, r#" letter-spacing="{:.2}""#, span.letter_spacing);
        }
        // text-decoration 可继承；只有与块级默认不同才输出（含显式取消）。
        if span.underline != base.underline || span.strikethrough != base.strikethrough {
            let _ = write!(
                attrs,
                r#" text-decoration="{}""#,
                deco_keyword(span.underline, span.strikethrough)
            );
        }
        attrs
    }

    /// PNG-encode a bitmap into a `data:` URI (the browser decodes it), cached per bitmap.
    ///
    /// Encoding is deterministic and the cache value owns a clone of the bitmap, so the key
    /// (pixel-buffer address + size) cannot be reused by a different bitmap while it is cached.
    fn image_data_uri(&mut self, pixmap: &crate::Pixmap) -> String {
        let key = (
            pixmap.pixels().as_ptr() as usize,
            pixmap.width(),
            pixmap.height(),
        );
        if let Some((_, uri)) = self.image_uris.get(&key) {
            return uri.clone();
        }
        let uri = format!("data:image/png;base64,{}", base64_encode(&pixmap.to_png()));
        self.image_uris.insert(key, (pixmap.clone(), uri.clone()));
        uri
    }
}

/// SVG color attribute fragment: ` prefix="#rrggbb"`, with a translucent color also emitting
/// ` prefix-opacity="…"`.
///
/// 8-digit hex (`#rrggbbaa`) is CSS Color 4 / SVG 2 only and is rejected by many
/// SVG → PDF / SVG 1.1 consumers; the alpha channel is therefore always split into a separate
/// `fill-opacity` / `stroke-opacity` attribute (consistent with how gradient stops use
/// `stop-opacity`). An opaque color produces exactly the old ` prefix="#rrggbb"` form.
fn color_attr_str(prefix: &str, c: Color) -> String {
    // 注意：必须用 r## —— 字面量 `"#`（引号后的 # 属于 hex 前缀）会提前终止 r#" 字符串。
    let mut s = format!(r##" {prefix}="#{:02x}{:02x}{:02x}""##, c.r, c.g, c.b);
    if c.a != 255 {
        s.push_str(&format!(r#" {prefix}-opacity="{:.3}""#, c.a as f64 / 255.0));
    }
    s
}

/// text-decoration keyword for an underline / strikethrough pair (used per span and for the
/// block-level default).
fn deco_keyword(underline: bool, strikethrough: bool) -> &'static str {
    match (underline, strikethrough) {
        (false, false) => "none",
        (true, false) => "underline",
        (false, true) => "line-through",
        (true, true) => "underline line-through",
    }
}

/// Number of wedges used to approximate a sweep gradient in SVG (2π/120 = 3° per step).
const SWEEP_WEDGES: usize = 120;

/// A square box of half-side `r` around `center` (bounds helper for sweep overlay radii).
fn square_bbox(center: Point, r: f64) -> Rect {
    Rect::new(center.x - r, center.y - r, center.x + r, center.y + r)
}

/// Bounding box of a point list (an empty list yields an empty box at the origin).
fn points_bbox(points: &[Point]) -> Rect {
    let Some(first) = points.first() else {
        return Rect::ZERO;
    };
    points
        .iter()
        .fold(Rect::new(first.x, first.y, first.x, first.y), |r, p| {
            Rect::new(
                r.min_x().min(p.x),
                r.min_y().min(p.y),
                r.max_x().max(p.x),
                r.max_y().max(p.y),
            )
        })
}

/// The ` spreadMethod` fragment for a gradient. `Pad` is the SVG default, so it is omitted
/// (keeping the common case byte-identical to before).
fn spread_attr(spread: GradientSpread) -> &'static str {
    match spread {
        GradientSpread::Pad => "",
        GradientSpread::Repeat => r#" spreadMethod="repeat""#,
        GradientSpread::Reflect => r#" spreadMethod="reflect""#,
    }
}

/// A gradient stop, with `matrix` baked into its colour. `stop-color` always uses the 6-digit
/// form; a translucent stop carries its alpha through `stop-opacity`. 8-digit hex is CSS Color 4 /
/// SVG 2 only and is rejected by many SVG -> PDF / SVG 1.1 consumers.
fn stop_svg(s: &GradientStop, matrix: ColorMatrix) -> String {
    let color = matrix.apply(s.color);
    let opacity = if color.a == 255 {
        String::new()
    } else {
        format!(r#" stop-opacity="{:.3}""#, f64::from(color.a) / 255.0)
    };
    format!(
        r##"<stop offset="{:.3}" stop-color="#{:02x}{:02x}{:02x}"{} />"##,
        s.offset, color.r, color.g, color.b, opacity
    )
}

/// Build the SVG path `d` for an arc / pie sector (using the native arc command `A` rather than
/// a Bézier approximation).
///
/// A full turn (|sweep| ≥ 360°) is emitted as **two** 180° arcs: per the SVG spec an `A`
/// segment whose start and end points coincide is dropped entirely, which would make a
/// 100%-slice pie (or a full circle stroke) render nothing on the SVG backend while the
/// raster backend draws a full circle.
fn arc_path_d(
    center: Point,
    radii: Vec2,
    start_angle: f64,
    sweep_angle: f64,
    sector: bool,
) -> String {
    let point_at = |angle: f64| -> (f64, f64) {
        (
            center.x + radii.x * angle.cos(),
            center.y + radii.y * angle.sin(),
        )
    };
    // 整圆（|sweep| ≥ 360°）拆成两段 180°：SVG 规范规定起终点重合的 A 段被整体忽略。
    let segments: Vec<(f64, f64)> = if sweep_angle.abs() >= std::f64::consts::TAU - 1e-9 {
        let half = sweep_angle / 2.0;
        vec![(start_angle, half), (start_angle + half, half)]
    } else {
        vec![(start_angle, sweep_angle)]
    };

    let mut d = String::new();
    let start = point_at(start_angle);
    if sector {
        // 扇形：M center L start [A ...]+ Z（与栅格端的 "M center L start [弧] end Z" 一致）。
        let _ = write!(
            d,
            "M {:.2} {:.2} L {:.2} {:.2}",
            center.x, center.y, start.0, start.1
        );
    } else {
        let _ = write!(d, "M {:.2} {:.2}", start.0, start.1);
    }
    for (a, s) in segments {
        // 大弧标志按单段弧度判断（拆分后每段恒为 180°，取 0 更稳妥）。
        let large_arc = if s.abs() > std::f64::consts::PI { 1 } else { 0 };
        // y-down 坐标系：正向 sweep = 顺时针 = SVG sweep-flag 1。
        let sweep_flag = if s >= 0.0 { 1 } else { 0 };
        let end = point_at(a + s);
        let _ = write!(
            d,
            " A {:.2} {:.2} 0 {} {} {:.2} {:.2}",
            radii.x, radii.y, large_arc, sweep_flag, end.0, end.1
        );
    }
    if sector {
        d.push_str(" Z");
    }
    d
}

/// XML text escaping (for `<text>` content).
///
/// Besides the three mandatory character entities, characters that XML 1.0 forbids outright
/// (C0 controls other than tab / LF / CR, plus U+FFFE / U+FFFF) are replaced with U+FFFD: a
/// single literal control byte would make the whole document unparseable for every consumer
/// (browsers, resvg, librsvg, Inkscape …), so dropping the character is strictly better than
/// emitting invalid XML.
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if is_xml_char(c) => out.push(c),
            _ => out.push('\u{fffd}'),
        }
    }
    out
}

/// Whether `c` may appear in an XML 1.0 document (see the XML 1.0 `Char` production).
fn is_xml_char(c: char) -> bool {
    matches!(c,
        '\u{20}'..='\u{d7ff}'
        | '\u{e000}'..='\u{fffd}'
        | '\u{10000}'..='\u{10ffff}')
}

fn escape_attr(s: &str) -> String {
    escape_text(s).replace('"', "&quot;")
}

/// Minimal base64 encoding (for SVG `data:` URIs), avoiding an extra dependency.
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Vec2;
    use crate::scene::{Element, Scene, SceneNode};
    use crate::scene::BlendMode;
    use crate::text::{FontStyle, FontWeight, FontWidth, TextAlign, TextBaseline, TextStyle};

    fn render(scene: &Scene) -> String {
        let mut svg = SvgRenderer::new(scene.width, scene.height).with_background(scene.background);
        scene.render(&mut svg);
        svg.into_string()
    }

    /// BlendMode 输出为 `mix-blend-mode`（Normal 不输出）。
    #[test]
    fn blend_mode_emits_mix_blend_mode() {
        let mut scene = Scene::new(20.0, 20.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 20.0, 20.0),
                FillStrokeStyle::fill(Color::rgb(0x80, 0x80, 0x80)),
            ))
            .with_blend_mode(BlendMode::Multiply),
        );
        let out = render(&scene);
        assert!(out.contains("mix-blend-mode:multiply"), "{out}");
        // Normal 节点不产生 blend 包装。
        let mut plain = Scene::new(20.0, 20.0);
        plain.push(Element::rect(
            Rect::new(0.0, 0.0, 20.0, 20.0),
            FillStrokeStyle::fill(Color::BLACK),
        ));
        assert!(!render(&plain).contains("mix-blend-mode"));
    }

    /// Porter-Duff 无法用 `mix-blend-mode` 表达：SVG 端退化为普通 `<g>`（不输出 blend）。
    #[test]
    fn porter_duff_degrades_without_mix_blend_mode() {
        let mut scene = Scene::new(20.0, 20.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 10.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_blend_mode(BlendMode::Clear),
        );
        let out = render(&scene);
        assert!(!out.contains("mix-blend-mode"), "{out}");
        assert!(BlendMode::Clear.is_porter_duff());
        assert!(!BlendMode::Multiply.is_porter_duff());
    }

    /// Mask 输出 `<mask>` 定义 + `mask="url(#mask0)"`。
    #[test]
    fn mask_emits_svg_mask() {
        let mut scene = Scene::new(20.0, 20.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 20.0, 20.0),
                FillStrokeStyle::fill(Color::rgb(0xff, 0x00, 0x00)),
            ))
            .with_mask(crate::scene::Mask::new(crate::scene::Clip::Rect(
                Rect::new(0.0, 0.0, 10.0, 20.0),
            ))),
        );
        let out = render(&scene);
        assert!(out.contains(r#"<mask id="mask0""#), "{out}");
        assert!(out.contains(r#"mask="url(#mask0)""#), "{out}");
    }

    /// Filter 输出 `<filter>` 定义（feGaussianBlur / feDropShadow）+ `filter="url(#filterN)"`。
    #[test]
    fn filter_emits_svg_filter() {
        let make = |f: crate::scene::Filter| {
            let mut scene = Scene::new(20.0, 20.0);
            scene.push_node(
                SceneNode::new(Element::rect(
                    Rect::new(0.0, 0.0, 10.0, 10.0),
                    FillStrokeStyle::fill(Color::BLACK),
                ))
                .with_filter(f),
            );
            render(&scene)
        };
        let blur = make(crate::scene::Filter::blur(2.0));
        assert!(blur.contains(r#"<filter id="filter0""#), "{blur}");
        assert!(blur.contains("feGaussianBlur"), "{blur}");
        assert!(blur.contains(r#"filter="url(#filter0)""#), "{blur}");

        let shadow = make(crate::scene::Filter::drop_shadow(
            3.0,
            3.0,
            2.0,
            Color::rgba(0x00, 0x00, 0x00, 128),
        ));
        assert!(shadow.contains("feDropShadow"), "{shadow}");
        assert!(shadow.contains(r#"flood-opacity="0.502""#), "{shadow}");
    }

    #[test]
    fn scene_metadata_title_desc_scale() {
        let scene = Scene::new(100.0, 50.0)
            .with_title("T")
            .with_description("D")
            .with_scale(2.0);
        // 尺寸收敛后：渲染器尺寸 = 输出尺寸；viewBox = 输出尺寸 / scale。
        // 这里显式传 scene 尺寸 → 输出 100×50，用户坐标系 50×25。
        let out = render(&scene);
        assert!(out.contains("<title>T</title>"));
        assert!(out.contains("<desc>D</desc>"));
        assert!(out.contains(r#"width="100.00" height="50.00" viewBox="0 0 50.00 25.00""#));
    }

    /// 未显式给出尺寸时回落为"scene 尺寸 × scale"（保持"scale 放大导出"的旧行为）。
    #[test]
    fn size_fallback_multiplies_scene_by_scale() {
        let scene = Scene::new(100.0, 50.0).with_scale(2.0);
        let mut svg = SvgRenderer::new(0.0, 0.0);
        scene.render(&mut svg);
        let out = svg.into_string();
        assert!(
            out.contains(r#"width="200.00" height="100.00" viewBox="0 0 100.00 50.00""#),
            "回落应把 scene 尺寸 × scale 作为输出尺寸，实际: {out}"
        );
        // 背景矩形应覆盖整个用户坐标系（viewBox 尺寸），而非输出尺寸。
        assert!(out.contains(r##"width="100.00" height="50.00" fill="#ffffff""##));
    }

    #[test]
    fn ellipse_rounded_rect_polygon_native_tags() {
        let mut scene = Scene::new(200.0, 200.0);
        scene.push(Element::ellipse(
            Point::new(10.0, 10.0),
            Vec2::new(30.0, 15.0),
            0.0,
            FillStrokeStyle::fill(Color::BLACK),
        ));
        scene.push(Element::rounded_rect(
            Rect::new(50.0, 50.0, 90.0, 70.0),
            5.0,
            FillStrokeStyle::fill(Color::BLACK),
        ));
        scene.push(Element::polygon(
            vec![
                Point::new(0.0, 0.0),
                Point::new(10.0, 0.0),
                Point::new(5.0, 10.0),
            ],
            FillStrokeStyle::fill(Color::BLACK),
        ));
        let out = render(&scene);
        assert!(out.contains("<ellipse cx=\"10.00\" cy=\"10.00\" rx=\"30.00\" ry=\"15.00\""));
        assert!(
            out.contains(r#"<rect x="50.00" y="50.00" width="40.00" height="20.00" rx="5.00""#)
        );
        assert!(out.contains("<polygon points=\"0.00,0.00 10.00,0.00 5.00,10.00\""));
    }

    #[test]
    fn arc_and_pie_native_path() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::arc(
            Point::new(50.0, 50.0),
            Vec2::new(40.0, 30.0),
            0.0,
            std::f64::consts::FRAC_PI_2,
            Stroke::new(Color::BLACK, 2.0),
        ));
        scene.push(Element::pie(
            Point::new(50.0, 50.0),
            30.0,
            0.0,
            std::f64::consts::FRAC_PI_2,
            FillStrokeStyle::fill(Color::BLACK),
        ));
        let out = render(&scene);
        // Arcs use the SVG native A command; a pie sector includes the center start point and a
        // Z close.
        assert!(out.contains("A 40.00 30.00"));
        assert!(out.contains("M 50.00 50.00 L "));
        assert!(out.contains(" Z"));
    }

    #[test]
    fn radial_gradient_and_dash() {
        let mut scene = Scene::new(100.0, 100.0);
        let radial = crate::scene::RadialGradient::new(
            Point::new(50.0, 50.0),
            20.0,
            vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::WHITE,
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::BLACK,
                },
            ],
        );
        scene.push(Element::circle(
            Point::new(50.0, 50.0),
            20.0,
            FillStrokeStyle {
                blend: None,
                fill: Some(radial.into()),
                stroke: Some(Stroke::dashed(Color::BLACK, 1.0, vec![3.0, 2.0])),
            },
        ));
        let out = render(&scene);
        assert!(out.contains("<radialGradient"));
        assert!(out.contains("gradientUnits=\"userSpaceOnUse\""));
        assert!(out.contains("stroke-dasharray=\"3.00,2.00\""));
        assert!(out.contains("stroke-miterlimit=\"10.00\""));
    }

    /// spread：`Pad` 是 SVG 默认值（不写属性），其余映射到同名的 `spreadMethod`。
    #[test]
    fn gradient_spread_maps_to_spread_method() {
        let grad = LinearGradient::new(
            Point::new(0.0, 0.0),
            Point::new(10.0, 0.0),
            vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::WHITE,
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::BLACK,
                },
            ],
        );
        let scene_with = |g: LinearGradient| {
            let mut s = Scene::new(100.0, 100.0);
            s.push(Element::rect(
                Rect::new(0.0, 0.0, 100.0, 100.0),
                FillStrokeStyle::fill_gradient(g),
            ));
            s
        };
        let pad = render(&scene_with(grad.clone()));
        assert!(!pad.contains("spreadMethod"), "Pad 应省略属性: {pad}");
        let reflect = render(&scene_with(
            grad.clone().with_spread(GradientSpread::Reflect),
        ));
        assert!(reflect.contains(r#"spreadMethod="reflect""#));
        let repeat = render(&scene_with(grad.with_spread(GradientSpread::Repeat)));
        assert!(repeat.contains(r#"spreadMethod="repeat""#));
    }

    /// sweep：SVG 无 conic 画法，退化为「形状作 clipPath + 逐扇区实心填充」，形状自身不再填充。
    #[test]
    fn sweep_gradient_becomes_clipped_wedges() {
        let mut scene = Scene::new(100.0, 100.0);
        let g = crate::scene::SweepGradient::full(
            Point::new(50.0, 50.0),
            0.0,
            vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(0xff, 0x00, 0x00),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::rgb(0x00, 0x00, 0xff),
                },
            ],
        );
        scene.push(Element::circle(
            Point::new(50.0, 50.0),
            40.0,
            FillStrokeStyle::fill_gradient(g),
        ));
        let out = render(&scene);
        assert!(out.contains("<clipPath"), "应有裁切路径: {out}");
        assert!(out.contains(r#"clip-path="url(#swc"#));
        assert_eq!(
            out.matches(r#"<path d="M 50.00 50.00 L"#).count(),
            SWEEP_WEDGES,
            "每个扇区一个 wedge"
        );
        assert!(
            out.contains(r#"fill="none""#),
            "形状自身不再填充（由 wedge 着色）"
        );
    }

    /// sweep（部分角度 + Pad）：`[0, start_angle)` 的回卷扇区应取**起始色**——与栅格后端
    /// （逐像素按 mod-2π 角度取值，ramp 之前 Pad 钳到起始色）对齐；此前整段
    /// `[end_angle, start_angle)` gap 都被涂成结束色，在 start_angle ≠ 0 时产生可见接缝。
    #[test]
    fn sweep_partial_wrapped_wedges_take_start_color() {
        let mut scene = Scene::new(100.0, 100.0);
        let g = crate::scene::SweepGradient::new(
            Point::new(50.0, 50.0),
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
            vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(0xff, 0x00, 0x00),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::rgb(0x00, 0x00, 0xff),
                },
            ],
        );
        scene.push(Element::circle(
            Point::new(50.0, 50.0),
            40.0,
            FillStrokeStyle::fill_gradient(g),
        ));
        let out = render(&scene);
        // 角度位置 0 处的 wedge：弧起点 (cx+R, cy)，R = bbox 最远角距 = 40√2 ≈ 56.57；
        // 该 wedge 的角度回卷后位于 ramp 之前 → 起始色红（修复前被钳到结束色蓝）。
        let anchor = out
            .find(r#"L 106.57 50.00"#)
            .expect("应存在弧起点在角度 0 位置的 wedge");
        let close = out[anchor..]
            .find("/>")
            .map(|i| anchor + i + 2)
            .expect("wedge path 元素应闭合");
        let elem = &out[anchor..close];
        assert!(
            elem.contains(r##"fill="#ff0000""##),
            "角度 0（回卷到 ramp 之前）应为起始色红: {elem}"
        );
    }

    /// 圆角矩形：统一半径走原生 `<rect rx>`（输出与旧版一致），每角半径退化为 `<path>`。
    #[test]
    fn rounded_rect_uniform_uses_rect_per_corner_uses_path() {
        let scene_with = |radii: crate::scene::CornerRadii| {
            let mut s = Scene::new(20.0, 20.0);
            s.push(Element::rounded_rect(
                Rect::new(0.0, 0.0, 20.0, 20.0),
                radii,
                FillStrokeStyle::fill(Color::BLACK),
            ));
            s
        };
        let uniform = render(&scene_with(3.0.into()));
        assert!(
            uniform.contains(r#"<rect x="0.00" y="0.00" width="20.00" height="20.00" rx="3.00""#)
        );

        let per_corner = render(&scene_with(crate::scene::CornerRadii::new(
            6.0, 0.0, 0.0, 0.0,
        )));
        assert!(
            !per_corner.contains("rx="),
            "每角半径不能用 <rect rx>: {per_corner}"
        );
        assert!(
            per_corner.contains(r#"<path d=""#),
            "应退化为路径: {per_corner}"
        );
    }

    /// 4×4 测试图：四个 2×2 象限色块（左上红 / 右上绿 / 左下蓝 / 右下白）。
    fn quad_pixmap() -> crate::Pixmap {
        let mut px = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u32 {
            for x in 0..4u32 {
                let (r, g, b) = match (x < 2, y < 2) {
                    (true, true) => (255u8, 0u8, 0u8),
                    (false, true) => (0, 255, 0),
                    (true, false) => (0, 0, 255),
                    (false, false) => (255, 255, 255),
                };
                px.extend_from_slice(&[r, g, b, 255]);
            }
        }
        crate::Pixmap::from_rgba8(4, 4, px).unwrap()
    }

    /// 图片采样质量 → `image-rendering` 提示（Bilinear 是默认值，不输出）。
    #[test]
    fn image_quality_maps_to_image_rendering() {
        use crate::scene::ImageQuality;
        let scene_with = |q: ImageQuality| {
            let mut s = Scene::new(8.0, 8.0);
            s.push(Element::image(
                crate::SceneImage::from_pixmap(quad_pixmap()).with_quality(q),
                Rect::new(0.0, 0.0, 8.0, 8.0),
            ));
            s
        };
        assert!(
            render(&scene_with(ImageQuality::Nearest)).contains(r#"image-rendering="pixelated""#)
        );
        assert!(!render(&scene_with(ImageQuality::Bilinear)).contains("image-rendering"));
        assert!(
            render(&scene_with(ImageQuality::Bicubic))
                .contains(r#"image-rendering="high-quality""#)
        );
    }

    /// `ObjectFit::Tile` → `<pattern>`（瓦片按原始像素尺寸）+ 覆盖 frame 的 `<rect>`。
    #[test]
    fn tile_object_fit_emits_a_pattern() {
        let mut scene = Scene::new(8.0, 8.0);
        scene.push(Element::image(
            crate::SceneImage::from_pixmap(quad_pixmap()).with_object_fit(crate::ObjectFit::Tile),
            Rect::new(0.0, 0.0, 8.0, 8.0),
        ));
        let out = render(&scene);
        assert!(
            out.contains(r#"<pattern id="img0" patternUnits="userSpaceOnUse""#),
            "{out}"
        );
        assert!(
            out.contains(r#"width="4.00" height="4.00""#),
            "瓦片按原始像素尺寸: {out}"
        );
        assert!(out.contains(r#"fill="url(#img0)""#), "{out}");
    }

    /// `Fill::Image` → `<pattern>` + 形状上的 `fill="url(#img…)"`。
    #[test]
    fn image_fill_emits_a_pattern() {
        let mut scene = Scene::new(8.0, 8.0);
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 8.0, 8.0),
            FillStrokeStyle::fill_gradient(crate::scene::ImageFill::natural(
                quad_pixmap(),
                Point::new(0.0, 0.0),
            )),
        ));
        let out = render(&scene);
        assert!(out.contains(r#"<pattern id="img0""#), "{out}");
        assert!(out.contains(r#"fill="url(#img0)""#), "{out}");
    }

    /// 抗锯齿开关：关闭的形状带 `shape-rendering="crispEdges"`，且能被整棵子树继承。
    #[test]
    fn antialias_off_emits_crisp_edges() {
        let rect = |w: f64| {
            Element::rect(
                Rect::new(0.0, 0.0, w, w),
                FillStrokeStyle::fill(Color::BLACK),
            )
        };

        let mut scene = Scene::new(20.0, 20.0);
        scene.push(SceneNode::new(rect(10.0)).with_antialias(false));
        scene.push(rect(5.0));
        let out = render(&scene);
        assert_eq!(
            out.matches(r#"shape-rendering="crispEdges""#).count(),
            1,
            "只有关闭的那个形状带提示: {out}"
        );

        // 容器关闭 → 子树两个形状都带上（属性沿子树继承）。
        let mut nested = Scene::new(20.0, 20.0);
        nested.push_node(
            SceneNode::group(vec![SceneNode::new(rect(2.0)), SceneNode::new(rect(3.0))])
                .with_antialias(false),
        );
        let out = render(&nested);
        assert_eq!(
            out.matches(r#"shape-rendering="crispEdges""#).count(),
            2,
            "子树继承容器的设置: {out}"
        );
    }

    /// 色彩矩阵烘进 paint（方案 B）：灰度后输出的是灰 hex，而不是原色。
    #[test]
    fn color_matrix_is_baked_into_paints() {
        let mut scene = Scene::new(20.0, 20.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 20.0, 20.0),
                FillStrokeStyle::fill(Color::rgb(0xff, 0x00, 0x00)),
            ))
            .with_color_matrix(crate::scene::ColorMatrix::grayscale()),
        );
        let out = render(&scene);
        // 0.213 × 255 ≈ 54 = 0x36。
        assert!(out.contains(r##"fill="#363636""##), "灰化后的填充: {out}");
        assert!(!out.contains(r##"fill="#ff0000""##), "不应保留原色: {out}");
    }

    /// 嵌套色彩矩阵：子节点灰化 + 父容器增亮 0.5 → 54 × 0.5 = 27 = 0x1b。
    #[test]
    fn nested_color_matrices_compose() {
        let child = SceneNode::new(Element::rect(
            Rect::new(0.0, 0.0, 20.0, 20.0),
            FillStrokeStyle::fill(Color::rgb(0xff, 0x00, 0x00)),
        ))
        .with_color_matrix(crate::scene::ColorMatrix::grayscale());
        let group = SceneNode::group(vec![child])
            .with_color_matrix(crate::scene::ColorMatrix::brightness(0.5));
        let mut scene = Scene::new(20.0, 20.0);
        scene.push_node(group);
        let out = render(&scene);
        assert!(out.contains(r##"fill="#1b1b1b""##), "组合后的填充: {out}");
    }

    #[test]
    fn opacity_name_visibility() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 10.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_opacity(0.4)
            .with_name("a"),
        );
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(20.0, 0.0, 30.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_visible(false),
        );
        let out = render(&scene);
        assert!(out.contains(r#"<g id="a">"#));
        assert!(out.contains(r#"<g opacity="0.400">"#));
        // Hidden nodes should not output their rectangle.
        assert!(!out.contains(r#"x="20.00""#));
    }

    #[test]
    fn text_escaping() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::text(
            "a <b> & \"c\"",
            Point::new(1.0, 2.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out = render(&scene);
        assert!(out.contains("a &lt;b&gt; &amp; \"c\""));
    }

    #[test]
    fn text_align_anchor() {
        let mut scene = Scene::new(200.0, 100.0);
        let style = |align| TextStyle::new(Color::BLACK, 12.0, "sans-serif").with_align(align);
        scene.push(Element::text(
            "L",
            Point::new(10.0, 10.0),
            style(TextAlign::Left),
        ));
        scene.push(Element::text(
            "C",
            Point::new(100.0, 10.0),
            style(TextAlign::Center),
        ));
        scene.push(Element::text(
            "R",
            Point::new(190.0, 10.0),
            style(TextAlign::Right),
        ));
        let out = render(&scene);
        assert!(out.contains(r#"text-anchor="start""#));
        assert!(out.contains(r#"text-anchor="middle""#));
        assert!(out.contains(r#"text-anchor="end""#));
    }

    #[test]
    fn text_baseline_and_font_attrs() {
        let mut scene = Scene::new(200.0, 100.0);
        scene.push(Element::text(
            "b",
            Point::new(10.0, 10.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif")
                .with_baseline(TextBaseline::Middle)
                .with_weight(FontWeight::Bold)
                .with_style(FontStyle::Italic)
                .with_line_height(18.0),
        ));
        let out = render(&scene);
        assert!(out.contains(r#"dominant-baseline="alphabetic""#));
        assert!(out.contains(r#"font-weight="700""#));
        assert!(out.contains(r#"font-style="italic""#));
        assert!(out.contains(r#"style="line-height:18.00""#));
    }

    #[test]
    fn node_and_layer_transform_matrix() {
        use crate::geometry::Transform;
        use crate::scene::Layer;
        let mut scene = Scene::new(100.0, 100.0);
        // Node transform → <g transform="matrix(...)">
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 10.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_transform(Transform::translate(5.0, 7.0)),
        );
        // Layer transform: folded into the DrawCtx and composed with the node transform, then
        // written on the element itself (no nested `<g transform>` any more).
        let mut layer = Layer::new("l").with_transform(Transform::translate(1.0, 2.0));
        layer.push(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 10.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_transform(Transform::translate(5.0, 7.0)),
        );
        scene.push_layer(layer);
        let out = render(&scene);
        // 默认层节点：translate(5, 7)
        assert!(out.contains(r#"matrix(1.000000 0.000000 0.000000 1.000000 5.000000 7.000000)"#));
        // 图层内节点：translate(1, 2) ∘ translate(5, 7) = translate(6, 9)
        assert!(out.contains(r#"matrix(1.000000 0.000000 0.000000 1.000000 6.000000 9.000000)"#));
    }

    #[test]
    fn layer_render_order_bottom_to_top() {
        use crate::scene::Layer;
        let mut scene = Scene::new(100.0, 100.0);
        // Default layer nodes (bottom-most)
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            FillStrokeStyle::fill(Color::BLACK),
        ));
        scene.push_layer(
            Layer::new("bottom").with_nodes(vec![SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 5.0, 5.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))]),
        );
        scene.push_layer(
            Layer::new("top").with_nodes(vec![SceneNode::new(Element::circle(
                Point::new(0.0, 0.0),
                1.0,
                FillStrokeStyle::fill(Color::BLACK),
            ))]),
        );
        let out = render(&scene);
        let bg_idx = out.find("width=\"10.00\"").expect("默认层矩形");
        let bottom_idx = out.find(r#"<g id="bottom">"#).expect("bottom 图层");
        let top_idx = out.find(r#"<g id="top">"#).expect("top 图层");
        assert!(
            bg_idx < bottom_idx && bottom_idx < top_idx,
            "渲染顺序应为 默认层 < bottom < top"
        );
    }

    #[test]
    fn path_closed_vs_open() {
        use kurbo::BezPath;
        let mut scene = Scene::new(100.0, 100.0);
        // open path
        let mut open = BezPath::new();
        open.move_to((0.0, 0.0));
        open.line_to((10.0, 0.0));
        scene.push(Element::Path {
            path: open,
            style: FillStrokeStyle::stroke(Color::BLACK, 1.0),
            closed: false,
        });
        // closed path
        let mut closed = BezPath::new();
        closed.move_to((20.0, 0.0));
        closed.line_to((30.0, 0.0));
        closed.line_to((25.0, 10.0));
        scene.push(Element::Path {
            path: closed,
            style: FillStrokeStyle::stroke(Color::BLACK, 1.0),
            closed: true,
        });
        let out = render(&scene);
        // kurbo to_svg output format: M0,0 L10,0 (no spaces, no trailing-zero decimals).
        // Open-path d has no Z close; closed-path d ends with Z.
        assert!(
            out.contains(r#"d="M0,0 L10,0""#),
            "开放路径 d 应为 M0,0 L10,0: {}",
            out
        );
        assert!(
            out.contains(r#"d="M20,0 L30,0 L25,10 Z""#),
            "闭合路径 d 应以 Z 结尾: {}",
            out
        );
    }

    #[test]
    fn prelaid_text_ignores_layout_in_svg() {
        use crate::text::RichSpan;
        use crate::text::measure_text;
        let mut scene = Scene::new(100.0, 100.0);
        let style = TextStyle::new(Color::BLACK, 12.0, "sans-serif");
        let m = measure_text(
            std::slice::from_ref(&RichSpan::new("hello", style.clone())),
            None,
        );
        scene.push(Element::Text {
            spans: vec![RichSpan::new("hello", style.clone())],
            position: Point::new(1.0, 2.0),
            style,
            layout: Some(m.layout),
        });
        let out = render(&scene);
        // SVG outputs <text> from concatenated spans, independent of the pre-laid-out layout.
        assert!(out.contains(">hello</text>"));
        assert!(!out.contains("path"));
    }

    #[test]
    fn font_family_attr_is_css_normalized_and_xml_escaped() {
        use crate::text::TextStyle;
        let mut scene = Scene::new(100.0, 100.0);
        // Space-containing family name + generic family + special characters, verifying the
        // two-layer escaping:
        // CSS layer (font_family_css): quoted; XML layer (escape_attr): & → &amp;
        let style = TextStyle::new(
            Color::BLACK,
            12.0,
            "Helvetica Neue, Rock & Roll, sans-serif",
        );
        scene.push(Element::text("x", Point::new(1.0, 2.0), style));
        let out = render(&scene);
        // Expected attribute value: 'Helvetica Neue', 'Rock &amp; Roll', sans-serif
        // (space → single quotes; & XML-escaped; sans-serif generic family unquoted)
        assert!(out.contains(r#"font-family="'Helvetica Neue', 'Rock &amp; Roll', sans-serif""#));
        // Single-quoted family names should not be XML-escaped (single quotes are safe inside
        // double-quoted attributes)
        assert!(!out.contains("&apos;"));
    }

    #[test]
    fn text_decoration_spacing_stretch_emitted() {
        use crate::text::TextStyle;
        let mut scene = Scene::new(100.0, 100.0);
        let style = TextStyle::new(Color::BLACK, 12.0, "sans-serif")
            .with_underline(true)
            .with_strikethrough(true)
            .with_letter_spacing(2.0)
            .with_font_width(FontWidth::Condensed);
        scene.push(Element::text("x", Point::new(1.0, 2.0), style));
        let out = render(&scene);
        // Decoration / spacing / font width are output as SVG attributes.
        assert!(out.contains(r#"text-decoration="underline line-through""#));
        assert!(out.contains(r#"letter-spacing="2.00""#));
        assert!(out.contains(r#"font-stretch="75%""#));
    }

    #[test]
    fn clip_emits_clip_path_and_wraps_subtree() {
        use crate::scene::Clip;
        let mut scene = Scene::new(100.0, 100.0);
        // A rounded rectangle clipping a red rectangle
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 50.0, 50.0),
                FillStrokeStyle::fill(Color::rgb(0xff, 0x00, 0x00)),
            ))
            .with_clip(Clip::circle(Point::new(25.0, 25.0), 10.0)),
        );
        let out = render(&scene);
        // Should contain <clipPath id="clip0"> with a <circle> inside
        assert!(out.contains(
            r#"<clipPath id="clip0"><circle cx="25.00" cy="25.00" r="10.00"/></clipPath>"#
        ));
        // Should be wrapped in <g clip-path="url(#clip0)">
        assert!(out.contains(r#"<g clip-path="url(#clip0)">"#));
    }

    #[test]
    fn base64_encode_standard_vectors() {
        // RFC 4648 test vectors.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    /// 缺陷回归：XML 1.0 非法控制字符必须被替换，否则整份文档都解析不了。
    #[test]
    fn invalid_xml_control_chars_are_replaced() {
        assert_eq!(escape_text("a\u{0}b\u{1}c"), "a\u{fffd}b\u{fffd}c");
        // 合法的空白（tab / LF / CR）必须原样保留。
        assert_eq!(escape_text("a\tb\nc\rd"), "a\tb\nc\rd");
        // 实体与普通非 ASCII 不受影响。
        assert_eq!(escape_text("<&>é"), "&lt;&amp;&gt;é");

        // 端到端：含控制字符的文本仍输出可解析的 SVG（控制字符不会原样出现）。
        let mut scene = Scene::new(60.0, 30.0);
        scene.push(Element::text(
            "A\u{7}B",
            Point::new(2.0, 20.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out = render(&scene);
        assert!(!out.contains('\u{7}'), "SVG 输出仍含非法控制字符");
        assert!(out.contains("A\u{fffd}B"), "{out}");
    }

    /// Build a solid single-color RGBA8 pixmap image.
    fn test_image(w: u32, h: u32, fill: u8) -> crate::SceneImage {
        let pixels = vec![fill; (w * h * 4) as usize];
        crate::SceneImage::from_rgba8(w, h, pixels).unwrap()
    }

    /// 逐图元混合（`FillStrokeStyle::blend`）：只包裹该图元一个组，且 `<g>` 配平；
    /// Porter-Duff 算子无 CSS 等价物，退化为不包裹（与层级混合的处理一致）。
    #[test]
    fn per_shape_blend_wraps_one_element() {
        let mut scene = Scene::new(40.0, 40.0);
        // mix 模式：包一层
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 20.0, 20.0),
            FillStrokeStyle::fill(Color::rgb(255, 0, 0)).with_blend(BlendMode::Multiply),
        ));
        // Porter-Duff：不包裹
        scene.push(Element::rect(
            Rect::new(20.0, 0.0, 40.0, 20.0),
            FillStrokeStyle::fill(Color::rgb(0, 0, 255)).with_blend(BlendMode::Xor),
        ));
        let out = render(&scene);
        assert_eq!(
            out.matches(r#"<g style="mix-blend-mode:multiply">"#).count(),
            1,
            "{out}"
        );
        assert_eq!(
            out.matches("<g").count(),
            out.matches("</g>").count(),
            "混合组必须成对闭合: {out}"
        );
        // 默认（None）与 Normal 都不包裹：上面的 Xor 之外再无 mix-blend-mode
        assert_eq!(out.matches("mix-blend-mode:").count(), 1, "{out}");
    }

    /// 无状态契约：节点变换写在图元自己的 `transform` 上，不再包一层 `<g transform>`。
    #[test]
    fn node_transform_is_emitted_on_the_element() {
        use crate::geometry::Transform;
        let mut scene = Scene::new(40.0, 40.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(0.0, 0.0, 10.0, 10.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_transform(Transform::translate(3.0, 4.0)),
        );
        let out = render(&scene);
        let shape = out
            .lines()
            .find(|l| l.starts_with("<rect") && l.contains(r#"width="10.00""#))
            .expect("应输出该矩形");
        assert!(shape.contains(r#"transform="matrix("#), "{out}");
        assert!(shape.trim_end().ends_with("/>"), "变换应是属性而非包裹组: {out}");
        assert!(
            !out.contains("<g transform="),
            "不应再有 <g transform> 包裹: {out}"
        );
    }

    /// 合成作用域必须成对闭合（push/pop 由遍历的一处代码保证，这里锁住输出）。
    #[test]
    fn composite_scopes_are_balanced() {
        use crate::scene::{Clip, Filter, Mask};
        let mut scene = Scene::new(40.0, 40.0);
        scene.push_node(
            SceneNode::new(Element::rect(
                Rect::new(2.0, 2.0, 20.0, 20.0),
                FillStrokeStyle::fill(Color::BLACK),
            ))
            .with_clip(Clip::rect(Rect::new(0.0, 0.0, 20.0, 20.0)))
            .with_opacity(0.5)
            .with_blend_mode(BlendMode::Multiply)
            .with_filter(Filter::blur(1.5))
            .with_mask(Mask::new(Clip::circle(Point::new(10.0, 10.0), 8.0)))
            .with_name("badge"),
        );
        let out = render(&scene);
        let opens = out.matches("<g").count();
        let closes = out.matches("</g>").count();
        assert_eq!(opens, closes, "<g> 未配平 ({opens} vs {closes}): {out}");
        assert!(opens >= 5, "六个作用域属性应各开一个组: {out}");
    }

    /// 文本：节点变换 + 自身旋转合并到**一个** transform 属性里（先旋转，再累积变换）。
    #[test]
    fn text_transform_merges_rotation_with_node_transform() {
        use crate::geometry::Transform;
        let mut style = TextStyle::new(Color::BLACK, 12.0, "sans-serif");
        style.rotation = std::f64::consts::FRAC_PI_2;
        let mut scene = Scene::new(60.0, 60.0);
        scene.push_node(
            SceneNode::new(Element::text("hi", Point::new(10.0, 20.0), style))
                .with_transform(Transform::translate(5.0, 6.0)),
        );
        let out = render(&scene);
        assert_eq!(
            out.matches("transform=").count(),
            1,
            "只应有文本自己的一个 transform 属性: {out}"
        );
        let tf = out
            .split("transform=\"")
            .nth(1)
            .expect("文本应带 transform");
        assert!(tf.contains("matrix("), "应叠加累积变换: {out}");
        assert!(tf.contains("rotate("), "应保留自身旋转: {out}");
    }

    /// 同一张位图被多个元素复用时只编码一次（PNG + base64 都很贵）。
    #[test]
    fn image_data_uri_is_encoded_once_per_bitmap() {
        let img = test_image(4, 4, 0x80);
        let mut scene = Scene::new(60.0, 60.0);
        for frame in [
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Rect::new(20.0, 0.0, 30.0, 10.0),
            Rect::new(0.0, 20.0, 10.0, 30.0),
        ] {
            scene.push(Element::image(img.clone(), frame));
        }

        let mut svg = SvgRenderer::new(60.0, 60.0);
        scene.render(&mut svg);
        assert_eq!(svg.image_uris.len(), 1, "同一张位图只应编码一次");
        let out = svg.into_string();
        assert_eq!(
            out.matches("data:image/png;base64,").count(),
            3,
            "每个元素仍各自引用 data URI"
        );
    }

    #[test]
    fn image_emits_data_uri_and_contain_meet() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::image(
            test_image(4, 4, 255),
            Rect::new(0.0, 0.0, 10.0, 20.0),
        ));
        let out = render(&scene);
        // bitmap → PNG → data:image/png;base64,<real PNG>
        assert!(out.contains(r#"href="data:image/png;base64,"#));
        assert!(out.contains(r#"width="10.00" height="20.00""#));
        assert!(out.contains(r#"preserveAspectRatio="xMidYMid meet""#));
    }

    #[test]
    fn image_object_fit_none_uses_raw_pixel_size() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::image(
            test_image(30, 40, 255).with_object_fit(crate::ObjectFit::None),
            Rect::new(5.0, 6.0, 105.0, 106.0),
        ));
        let out = render(&scene);
        // None: preserveAspectRatio="none" and width/height use the original pixel size (30x40).
        assert!(out.contains(r#"x="5.00" y="6.00" width="30.00" height="40.00""#));
        assert!(out.contains(r#"preserveAspectRatio="none""#));
    }

    #[test]
    fn image_object_fit_fill_maps_to_none() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::image(
            test_image(10, 10, 255).with_object_fit(crate::ObjectFit::Fill),
            Rect::new(0.0, 0.0, 10.0, 10.0),
        ));
        let out = render(&scene);
        // Fill: use frame size + preserveAspectRatio="none".
        assert!(out.contains(r#"width="10.00" height="10.00""#));
        assert!(out.contains(r#"preserveAspectRatio="none""#));
    }

    #[test]
    fn image_respects_opacity() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push_node(
            SceneNode::from(Element::image(
                test_image(10, 10, 255),
                Rect::new(0.0, 0.0, 10.0, 10.0),
            ))
            .with_opacity(0.5),
        );
        let out = render(&scene);
        assert!(out.contains(r#"opacity="0.500""#));
    }

    #[test]
    fn text_baseline_shift_and_background_emitted() {
        use crate::text::TextStyle;
        let mut scene = Scene::new(200.0, 100.0);
        // Superscript: positive baseline_shift → negative baseline-shift (move up).
        let sup = TextStyle::new(Color::BLACK, 12.0, "sans-serif").with_baseline_shift(6.0);
        scene.push(Element::text("x²", Point::new(10.0, 50.0), sup));
        // Inline background: outputs a background <rect>.
        let code = TextStyle::new(Color::BLACK, 12.0, "sans-serif")
            .with_background_color(Some(Color::rgb(0xf0, 0xf0, 0xf0)));
        scene.push(Element::text("code", Point::new(30.0, 50.0), code));
        let out = render(&scene);
        assert!(out.contains("baseline-shift=\"-6.00px\""));
        assert!(out.contains("<rect "));
        assert!(out.contains("fill=\"#f0f0f0\""));
    }

    #[test]
    fn text_background_uses_layout_exact_size() {
        use crate::text::{RichSpan, TextStyle, measure_text};
        let style = TextStyle::new(Color::BLACK, 12.0, "sans-serif")
            .with_background_color(Some(Color::rgb(0xf0, 0xf0, 0xf0)));
        let m = measure_text(
            std::slice::from_ref(&RichSpan::new("code", style.clone())),
            None,
        );
        // Providing a pre-laid-out layout → the background <rect> should use the exact layout width.
        let mut scene = Scene::new(200.0, 100.0);
        scene.push(Element::Text {
            spans: vec![RichSpan::new("code", style.clone())],
            position: Point::new(30.0, 50.0),
            style,
            layout: Some(m.layout),
        });
        let out = render(&scene);
        let expect_w = format!("{:.2}", m.metrics.width);
        let expect_h = format!("{:.2}", m.metrics.height);
        assert!(
            out.contains(&format!("width=\"{}\" height=\"{}\"", expect_w, expect_h)),
            "背景矩形应使用 layout 精确尺寸，但输出含: {}",
            out
        );
    }

    #[test]
    fn text_no_background_when_none() {
        use crate::text::TextStyle;
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::text(
            "plain",
            Point::new(10.0, 50.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out = render(&scene);
        // Without background_color, only the canvas background <rect> exists (no text background rect).
        assert_eq!(out.matches("<rect ").count(), 1);
    }

    /// 缺陷回归：文本背景矩形必须用**真实测量**的尺寸，而非 `font_size` 估算。
    ///
    /// 此前 `Element::text()` 不排版（`layout: None`），SVG 端回落到估算
    /// （宽约 `len * font_size * 0.6`、高约 `font_size * 1.3`），实测对 "Hello World"@20px
    /// 给出 132×26，而真实排版是 109.74×27.24 —— **宽度误差约 20%**，背景框明显偏大，
    /// 且与 [`crate::fit::scene_bounds`]（用真实测量）不一致。
    ///
    /// 现在 `Element::text()` 构造时即排版，两个后端共享同一份布局。
    #[test]
    fn text_background_uses_real_measurement() {
        use crate::text::TextStyle;

        let style = TextStyle::new(Color::BLACK, 20.0, "sans-serif")
            .with_background_color(Some(Color::rgb(0xff, 0xff, 0x00)));
        let el = Element::text("Hello World", Point::new(10.0, 40.0), style);
        // 无可用字体时排版为空，跳过（沙箱 / 精简镜像中可能没有字体）。
        let measured_w = match &el {
            Element::Text {
                layout: Some(l), ..
            } => l.width,
            _ => return,
        };

        let mut scene = Scene::new(300.0, 80.0);
        scene.push(el);
        let out = render(&scene);

        // 文本背景矩形（黄色）的宽度应等于排版宽度。
        let bg = out
            .lines()
            .find(|l| l.contains("#ffff00"))
            .expect("应输出文本背景矩形");
        let w: f64 = bg
            .split("width=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .and_then(|s| s.parse().ok())
            .expect("背景矩形应有 width");
        assert!(
            (w - measured_w).abs() < 0.5,
            "背景矩形宽度应等于排版宽度 {measured_w:.2}，实际 {w:.2}"
        );
    }

    /// `Element::text()` 构造时即排版，两个后端与 [`crate::fit`] 共享同一份布局。
    #[test]
    fn element_text_prelayouts() {
        use crate::text::TextStyle;

        // 有内容 → 排版。
        let el = Element::text(
            "Hello",
            Point::new(0.0, 0.0),
            TextStyle::new(Color::BLACK, 16.0, "sans-serif"),
        );
        match &el {
            Element::Text { layout, .. } => {
                // 无字体环境下排版为空，此时不应 panic 而应降级为 None。
                if let Some(l) = layout {
                    assert!(!l.lines.is_empty());
                    assert!(l.width > 0.0);
                }
            }
            _ => panic!("expected Text"),
        }

        // 空文本 → 不排版（避免无谓分配）。
        let empty = Element::text(
            "",
            Point::new(0.0, 0.0),
            TextStyle::new(Color::BLACK, 16.0, "sans-serif"),
        );
        match &empty {
            Element::Text { layout, .. } => assert!(layout.is_none(), "空文本不应排版"),
            _ => panic!("expected Text"),
        }

        // rich_text 同理。
        let rich = Element::rich_text(
            vec![crate::text::RichSpan::new(
                "ab",
                TextStyle::new(Color::BLACK, 16.0, "sans-serif"),
            )],
            Point::new(0.0, 0.0),
            TextStyle::new(Color::BLACK, 16.0, "sans-serif"),
        );
        match &rich {
            Element::Text { layout, .. } => {
                if let Some(l) = layout {
                    assert!(!l.lines.is_empty());
                }
            }
            _ => panic!("expected Text"),
        }
        let empty_rich = Element::rich_text(
            vec![],
            Point::new(0.0, 0.0),
            TextStyle::new(Color::BLACK, 16.0, "sans-serif"),
        );
        match &empty_rich {
            Element::Text { layout, .. } => assert!(layout.is_none()),
            _ => panic!("expected Text"),
        }
    }

    /// Bug 回归：渲染器未显式设置尺寸 / 背景时，回落到 [`Scene`] 的元数据
    /// （此前 `SvgRenderer::new(0.0, 0.0)` 会输出 `width="0.00" height="0.00"`，
    /// 且 `Scene::background` 被完全忽略）。
    #[test]
    fn falls_back_to_scene_size_and_background() {
        let mut scene = Scene::new(300.0, 200.0).with_background(Color::rgb(0x00, 0x00, 0xff));
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            FillStrokeStyle::fill(Color::RED),
        ));
        let mut svg = SvgRenderer::new(0.0, 0.0);
        scene.render(&mut svg);
        let out = svg.into_string();
        assert!(
            out.contains(r#"width="300.00" height="200.00" viewBox="0 0 300.00 200.00""#),
            "应回落到场景尺寸，实际输出: {out}"
        );
        assert!(
            out.contains(r##"fill="#0000ff""##),
            "应回落到场景背景色，实际输出: {out}"
        );
    }

    /// 渲染器显式设置的值优先于场景元数据（尺寸原样作为输出尺寸，scale 只影响 viewBox）。
    #[test]
    fn explicit_renderer_settings_win() {
        let scene = Scene::new(300.0, 200.0).with_scale(3.0);
        let mut svg = SvgRenderer::new(50.0, 40.0)
            .with_scale(2.0)
            .with_background(Color::GREEN);
        scene.render(&mut svg);
        let out = svg.into_string();
        assert!(out.contains(r#"width="50.00" height="40.00" viewBox="0 0 25.00 20.00""#));
        assert!(out.contains(r##"fill="#00ff00""##));
        // 显式 scale=2 应压过 scene 的 scale=3。
        assert!(
            !out.contains(r#"viewBox="0 0 16.67"#),
            "渲染器 scale 应优先: {out}"
        );
    }

    /// Bug 回归：整圆（|sweep| = 360°）在 SVG 中必须拆成两段 180° 弧。
    ///
    /// SVG 规范规定起终点重合的 `A` 段被整体忽略，单段写法会让 100% 扇形（整圆饼图）
    /// 在 SVG 端什么都不画，而栅格端画出整圆。
    #[test]
    fn full_circle_arc_is_split_in_two() {
        let d = arc_path_d(
            Point::new(50.0, 50.0),
            Vec2::new(30.0, 30.0),
            0.0,
            std::f64::consts::TAU,
            true,
        );
        assert_eq!(
            d.matches(" A ").count(),
            2,
            "整圆应拆成两段弧，实际 d = {d}"
        );
        assert!(d.starts_with("M 50.00 50.00 L "), "扇形应含中心点: {d}");
        assert!(d.ends_with(" Z"), "扇形应闭合: {d}");
        // 两段的起终点不能重合（否则又被忽略）。
        let open_pie = arc_path_d(
            Point::new(50.0, 50.0),
            Vec2::new(30.0, 30.0),
            0.0,
            std::f64::consts::TAU,
            false,
        );
        assert_eq!(open_pie.matches(" A ").count(), 2, "整圆弧: {open_pie}");
        // 非整圆仍是单段。
        let normal = arc_path_d(
            Point::new(50.0, 50.0),
            Vec2::new(30.0, 30.0),
            0.0,
            std::f64::consts::FRAC_PI_2,
            true,
        );
        assert_eq!(normal.matches(" A ").count(), 1, "普通扇形: {normal}");
    }

    /// 半透明渐变 stop：用 `stop-opacity` 表达 alpha（8 位 hex 在 SVG 1.1 / 部分
    /// SVG→PDF 工具链中不被识别）。
    #[test]
    fn gradient_stop_alpha_uses_stop_opacity() {
        let mut scene = Scene::new(100.0, 100.0);
        let grad = LinearGradient::new(
            Point::new(0.0, 0.0),
            Point::new(100.0, 0.0),
            vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgba(0xff, 0x00, 0x00, 128),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::rgb(0x00, 0x00, 0xff),
                },
            ],
        );
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 100.0, 100.0),
            FillStrokeStyle {
                blend: None,
                fill: Some(grad.into()),
                stroke: None,
            },
        ));
        let out = render(&scene);
        assert!(
            out.contains(r##"stop-color="#ff0000" stop-opacity="0.502""##),
            "半透明 stop 应输出 stop-opacity: {out}"
        );
        assert!(
            out.contains(r##"stop-color="#0000ff" />"##),
            "不透明 stop 不应带 stop-opacity: {out}"
        );
    }

    /// 缺陷回归：富文本的每个 span 必须输出自己的样式（此前把 spans 拼成纯文本，
    /// 颜色/字号/字重全部退化为块级单一样式，SVG 与 vello 不一致）。
    #[test]
    fn rich_text_spans_emit_tspan_with_own_style() {
        use crate::text::RichSpan;
        let mut scene = Scene::new(300.0, 60.0);
        scene.push(Element::rich_text(
            vec![
                RichSpan::new(
                    "red ",
                    TextStyle::new(Color::rgb(0xff, 0x00, 0x00), 20.0, "sans-serif")
                        .with_weight(FontWeight::Bold),
                ),
                RichSpan::new(
                    "blue",
                    TextStyle::new(Color::rgb(0x00, 0x00, 0xff), 12.0, "sans-serif"),
                ),
            ],
            Point::new(10.0, 30.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out = render(&scene);
        assert!(out.contains("<tspan"), "富文本应输出 tspan: {out}");
        assert!(
            out.contains(r##"fill="#ff0000""##)
                && out.contains(r##"font-size="20.00""##)
                && out.contains(r##"font-weight="700""##),
            "红色加粗 span 的样式应保留: {out}"
        );
        assert!(
            out.contains(r##"fill="#0000ff""##),
            "蓝色 span 的样式应保留: {out}"
        );
        assert!(out.contains(">red </tspan>"), "span 文本应完整: {out}");
        assert!(out.contains(">blue</tspan>"), "span 文本应完整: {out}");

        // 单 span、无换行的热路径保持纯文本输出（无 tspan）。
        let mut plain = Scene::new(100.0, 30.0);
        plain.push(Element::text(
            "plain",
            Point::new(1.0, 2.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out_plain = render(&plain);
        assert!(
            !out_plain.contains("<tspan"),
            "纯文本不应输出 tspan: {out_plain}"
        );
    }

    /// 缺陷回归：文本内含 `\n` 时必须逐行输出 tspan（SVG `<text>` 本身不换行，
    /// 此前整串输出会退化为一行，与 vello 的多行布局不一致）。
    #[test]
    fn multiline_text_emits_line_tspans() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::text(
            "line1\nline2",
            Point::new(5.0, 10.0),
            TextStyle::new(Color::BLACK, 12.0, "sans-serif"),
        ));
        let out = render(&scene);
        assert!(out.contains(">line1</tspan>"), "第一行内容缺失: {out}");
        assert!(out.contains(">line2</tspan>"), "第二行内容缺失: {out}");
        // 每行一个行级 tspan，且首行 dy=0、后续行按行距下移。
        let line_tspans: Vec<&str> = out.matches(r#"<tspan x="5.00" dy="#).collect();
        assert!(line_tspans.len() >= 2, "应有两个行级 tspan: {out}");
    }

    /// 缺陷回归：半透明 fill/stroke 必须拆成 `#rrggbb` + `*-opacity`，不能输出
    /// SVG 1.1 / SVG→PDF 不支持的 8 位 hex。
    #[test]
    fn translucent_color_uses_fill_and_stroke_opacity() {
        let mut scene = Scene::new(40.0, 40.0);
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 40.0, 40.0),
            FillStrokeStyle {
                blend: None,
                fill: Some(Color::rgba(0xff, 0x00, 0x00, 128).into()),
                stroke: Some(Stroke::new(Color::rgba(0x00, 0x00, 0xff, 128), 2.0)),
            },
        ));
        let out = render(&scene);
        assert!(
            out.contains(r##"fill="#ff0000" fill-opacity="0.502""##),
            "半透明 fill 应带 fill-opacity: {out}"
        );
        assert!(
            out.contains(r##"stroke="#0000ff" stroke-opacity="0.502""##),
            "半透明 stroke 应带 stroke-opacity: {out}"
        );
        assert!(
            !out.contains("#ff000080") && !out.contains("#0000ff80"),
            "不应输出 8 位 hex: {out}"
        );
    }

    // ——— 手绘填充（Fill::Sketch → <pattern>）———

    fn sketch_rect(color: crate::geometry::Color, style: SketchFillStyle) -> Scene {
        let mut scene = Scene::new(200.0, 200.0);
        scene.push(Element::rect(
            Rect::new(10.0, 10.0, 100.0, 80.0),
            FillStrokeStyle {
                blend: None,
                fill: Some(Fill::Sketch(SketchFill::new(color).with_style(style))),
                stroke: None,
            },
        ));
        scene
    }

    #[test]
    fn sketch_fill_emits_one_pattern_definition() {
        let out = render(&sketch_rect(
            Color::rgb(0x33, 0x66, 0x99),
            SketchFillStyle::Hachure,
        ));
        assert!(out.contains(r#"<pattern id="sk0""#), "{out}");
        assert!(out.contains(r#"patternUnits="userSpaceOnUse""#), "{out}");
        // 角度交给 patternTransform，tile 内只画竖线 → 任意角度都无缝。
        assert!(
            out.contains(r#"patternTransform="rotate(-41.00)""#),
            "{out}"
        );
        assert!(out.contains(r#"fill="url(#sk0)""#), "{out}");
        assert_eq!(out.matches("<pattern").count(), 1, "只应定义一次: {out}");
    }

    /// pattern 池：100 个同色同参数的矩形只产生一个 <pattern>；
    /// 这正是"元素数爆炸"防护在 SVG 侧的表现（体积与元素数无关）。
    #[test]
    fn identical_sketch_fills_share_one_pattern() {
        let mut scene = Scene::new(400.0, 400.0);
        for i in 0..100 {
            let x = (i % 10) as f64 * 20.0;
            let y = (i / 10) as f64 * 20.0;
            scene.push(Element::rect(
                Rect::new(x, y, x + 16.0, y + 16.0),
                FillStrokeStyle {
                    blend: None,
                    fill: Some(Fill::Sketch(SketchFill::new(Color::rgb(0xcc, 0x33, 0x33)))),
                    stroke: None,
                },
            ));
        }
        let out = render(&scene);
        assert_eq!(out.matches("<pattern").count(), 1, "pattern 数应 ≤1: {out}");
        assert_eq!(out.matches(r#"fill="url(#sk0)""#).count(), 100);
    }

    /// 4 种样式 × 2 种颜色 → 最多 4 个 pattern（每种组合一个）。
    #[test]
    fn pattern_pool_is_keyed_by_all_parameters() {
        let mut scene = Scene::new(300.0, 100.0);
        for (i, style) in [
            SketchFillStyle::Hachure,
            SketchFillStyle::CrossHatch,
            SketchFillStyle::Zigzag,
            SketchFillStyle::Dots,
        ]
        .into_iter()
        .enumerate()
        {
            scene.push(Element::rect(
                Rect::new(i as f64 * 70.0, 10.0, i as f64 * 70.0 + 60.0, 80.0),
                FillStrokeStyle {
                    blend: None,
                    fill: Some(Fill::Sketch(
                        SketchFill::new(Color::rgb(0x11, 0x22, 0x33)).with_style(style),
                    )),
                    stroke: None,
                },
            ));
        }
        let out = render(&scene);
        assert_eq!(out.matches("<pattern").count(), 4, "四种样式各一个: {out}");
        assert!(out.contains("<circle"), "Dots 用圆点: {out}");
        assert!(out.contains("<polyline"), "Zigzag 用折线: {out}");
    }

    /// 不同颜色必须各自成 pattern（去重不能吃掉颜色）。
    #[test]
    fn different_colors_get_different_patterns() {
        let mut scene = Scene::new(300.0, 100.0);
        for (i, c) in [
            Color::rgb(0xff, 0x00, 0x00),
            Color::rgb(0x00, 0xff, 0x00),
            Color::rgb(0x00, 0x00, 0xff),
        ]
        .into_iter()
        .enumerate()
        {
            scene.push(Element::rect(
                Rect::new(i as f64 * 90.0, 10.0, i as f64 * 90.0 + 80.0, 80.0),
                FillStrokeStyle {
                    blend: None,
                    fill: Some(Fill::Sketch(SketchFill::new(c))),
                    stroke: None,
                },
            ));
        }
        let out = render(&scene);
        assert_eq!(out.matches("<pattern").count(), 3, "{out}");
    }

    /// 半透明排线颜色必须拆成 stroke-opacity（与 fill/stroke 的惯例一致，
    /// 不能被 SVG→PDF 工具链拒绝）。
    #[test]
    fn translucent_sketch_color_uses_stroke_opacity() {
        let out = render(&sketch_rect(
            Color::rgba(0x33, 0x66, 0x99, 128),
            SketchFillStyle::Hachure,
        ));
        assert!(out.contains(r#"stroke-opacity="0.502""#), "{out}");
        assert!(!out.contains("#33669980"), "不应输出 8 位 hex: {out}");
    }

    /// tile 内容必须内缩半个线宽：贴边画的线会被 pattern 边界裁掉一半，
    /// 相邻 tile 又补不回来 → 排线会变成半宽虚线。
    #[test]
    fn pattern_tile_content_is_inset_from_the_edges() {
        let out = render(&sketch_rect(Color::BLACK, SketchFillStyle::Hachure));
        let gap = 4.0;
        assert!(
            out.contains(&format!(r#"x1="{:.2}""#, gap * 0.5)),
            "竖线应在 tile 中间: {out}"
        );
        assert!(!out.contains(r#"x1="0.00""#), "线不应贴在 tile 边缘: {out}");
    }

    /// 未开启手绘时，SVG 输出里不应出现任何 pattern（默认零影响）。
    #[test]
    fn no_pattern_without_a_sketch_fill() {
        let mut scene = Scene::new(100.0, 100.0);
        scene.push(Element::rect(
            Rect::new(10.0, 10.0, 90.0, 90.0),
            FillStrokeStyle::fill(Color::rgb(0x33, 0x66, 0x99)),
        ));
        let out = render(&scene);
        assert!(!out.contains("<pattern"), "{out}");
        assert!(!out.contains("<defs>"), "{out}");
    }

    fn render_with(scene: &Scene, f: impl FnOnce(SvgRenderer) -> SvgRenderer) -> String {
        let mut svg = f(SvgRenderer::new(scene.width, scene.height).with_background(Color::WHITE));
        scene.render(&mut svg);
        svg.into_string()
    }

    fn sized_scene() -> Scene {
        let mut scene = Scene::new(120.0, 60.0);
        scene.push(Element::rect(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            FillStrokeStyle::fill(Color::RED),
        ));
        scene
    }

    /// 默认（也是历史行为）：视口写死为输出尺寸。
    #[test]
    fn fixed_sizing_writes_width_and_height() {
        let out = render_with(&sized_scene(), |r| r);
        assert!(
            out.starts_with(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="120.00" height="60.00" viewBox="0 0 120.00 60.00">"#
            ),
            "{out}"
        );
    }

    /// 响应式：只写 viewBox，视口交给宿主 CSS（SVG 2 的 auto ≈ 100%）。
    #[test]
    fn intrinsic_sizing_omits_width_and_height() {
        let out = render_with(&sized_scene(), |r| r.with_sizing(SvgSizing::Intrinsic));
        assert!(
            out.starts_with(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120.00 60.00">"#
            ),
            "{out}"
        );
        assert!(!out.contains(r#"<svg width="#), "根节点不应带 width: {out}");
    }

    /// `style` 追加到根节点并做属性转义（下游用它写 max-width / background-color）。
    #[test]
    fn root_style_is_emitted_and_escaped() {
        let out = render_with(&sized_scene(), |r| {
            r.with_sizing(SvgSizing::Intrinsic)
                .with_style(r#"max-width: 120.000px; background-color: #ffffff;"#)
        });
        assert!(
            out.starts_with(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120.00 60.00" style="max-width: 120.000px; background-color: #ffffff;">"#
            ),
            "{out}"
        );

        // 引号必须转义，否则 style 属性会提前闭合。
        let out = render_with(&sized_scene(), |r| r.with_style(r#"content: "x""#));
        assert!(out.contains(r#"style="content: &quot;x&quot;""#), "{out}");
    }

    /// scale 只缩放 viewBox：Intrinsic 下 viewBox 仍是 输出尺寸/scale。
    #[test]
    fn intrinsic_sizing_keeps_scale_in_viewbox() {
        let out = render_with(&sized_scene(), |r| {
            r.with_scale(2.0).with_sizing(SvgSizing::Intrinsic)
        });
        assert!(
            out.starts_with(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 60.00 30.00">"#
            ),
            "{out}"
        );
    }
}
