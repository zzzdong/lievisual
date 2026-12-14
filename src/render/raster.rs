//! 纯像素搬运：预乘/非预乘转换、vello 位图 ↔ RGBA8，以及缩放重采样。
//!
//! 这一层只做"值 → 字节 / 像素"的换算，**不认识渲染状态**（画笔、变换栈、图层都在
//! [`super::vello_pixmap`] 里）。把它独立出来有两个好处：
//!
//! - 光栅化后端只管"怎么画"，像素格式的细节（预乘 alpha、行距、核宽）集中在这里；
//! - 重采样是纯函数，可脱离 `RenderContext` 单独测试与复用。
//!
//! 所有函数都是 `pub(crate)`：对外只暴露 [`crate::Pixmap`]（非预乘 RGBA8）这一种位图。

use vello_cpu::{PixelMetadata, Pixmap as VelloPixmap};

use crate::scene::ImageQuality;

/// 预乘 alpha 的分量还原为直通（非预乘）分量：`c = premul_c * 255 / a`（四舍五入）。
///
/// vello 的 `Pixmap` 保存的是 **预乘** alpha 像素，而 PNG（以及本 crate 的
/// [`crate::Pixmap`] RGBA8 约定）使用非预乘 alpha：直接把预乘值写进 PNG 会让所有
/// alpha<255 的像素（抗锯齿边缘、半透明填充、文字边缘）整体偏暗。
pub(crate) fn unpremultiply(c: u8, a: u8) -> u8 {
    if a == 0 {
        0
    } else if a == 255 {
        c
    } else {
        (((c as u32 * 255) + (a as u32 / 2)) / a as u32).min(255) as u8
    }
}

/// 通道值按 alpha 预乘（`c * a / 255`，四舍五入）。
pub(crate) fn premul(c: u8, a: u8) -> u8 {
    ((c as u32 * a as u32 + 127) / 255).min(255) as u8
}

/// vello 预乘 Pixmap → 非预乘 RGBA8 字节。
pub(crate) fn pixmap_to_rgba8(pixmap: &VelloPixmap) -> Vec<u8> {
    let mut data = Vec::with_capacity(pixmap.data().len() * 4);
    for p in pixmap.data() {
        data.extend_from_slice(&[
            unpremultiply(p.r, p.a),
            unpremultiply(p.g, p.a),
            unpremultiply(p.b, p.a),
            p.a,
        ]);
    }
    data
}

/// 直通 RGBA8 → vello 预乘 `Pixmap`（图片填充用；`draw_image` 走自己的缩放/blit 路径）。
pub(crate) fn pixmap_to_premul(pm: &crate::Pixmap) -> VelloPixmap {
    let mut bytes = Vec::with_capacity(pm.pixels().len());
    for p in pm.pixels().as_chunks::<4>().0 {
        let a = p[3];
        bytes.extend_from_slice(&[premul(p[0], a), premul(p[1], a), premul(p[2], a), a]);
    }
    VelloPixmap::from_parts(
        bytes,
        pm.width().min(u32::from(u16::MAX)) as u16,
        pm.height().min(u32::from(u16::MAX)) as u16,
        // 显式声明预乘 + 可能含透明（上方逐像素 `premul` 过）。
        PixelMetadata::new(vello_cpu::peniko::ImageAlphaType::AlphaPremultiplied, true),
    )
}

/// 按 [`ImageQuality`] 把 RGBA8 从 `sw×sh` 缩放到 `dw×dh`。
///
/// **可分离**滤波：先水平方向到预乘 `f32` 缓冲，再垂直方向回直通 RGBA8。插值在 **预乘**
/// 空间进行 —— 直通 RGBA 直接插值会让半透明像素与透明像素混合出偏暗的边缘（halo）。
///
/// `Nearest` 取最近像素；`Bilinear` 用三角核；`Bicubic` 用 Catmull-Rom（a = -0.5）。缩小时核
/// 会按比例加宽（`filter_scale`）退化为预滤波 —— 而单纯 2 抽头双线性缩小会产生明显锯齿。
/// 落在源之外的抽头按边缘像素钳制（edge extend）。
pub(crate) fn resize_rgba8(
    src: &[u8],
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    quality: ImageQuality,
) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return vec![0u8; (dw as usize) * (dh as usize) * 4];
    }
    let xs = axis_weights(quality, sw, dw);
    let ys = axis_weights(quality, sh, dh);

    // 水平：src → 预乘 f32（dw × sh）。
    let mut tmp = vec![0.0f32; (dw as usize) * (sh as usize) * 4];
    for y in 0..sh {
        let row = (y * sw) as usize * 4;
        for (dx, (first, w)) in xs.iter().enumerate() {
            let mut acc = [0.0f32; 4];
            for (i, wi) in w.iter().enumerate() {
                let sx = (*first + i as i64).clamp(0, i64::from(sw) - 1) as usize;
                let p = &src[row + sx * 4..row + sx * 4 + 4];
                let a = f32::from(p[3]) / 255.0;
                let wf = *wi as f32;
                acc[0] += wf * f32::from(p[0]) * a;
                acc[1] += wf * f32::from(p[1]) * a;
                acc[2] += wf * f32::from(p[2]) * a;
                acc[3] += wf * f32::from(p[3]);
            }
            let o = (y as usize * dw as usize + dx) * 4;
            tmp[o..o + 4].copy_from_slice(&acc);
        }
    }

    // 垂直：预乘 f32 → 直通 RGBA8。
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
    for (dy, (first, w)) in ys.iter().enumerate() {
        for x in 0..dw as usize {
            let mut acc = [0.0f32; 4];
            for (i, wi) in w.iter().enumerate() {
                let sy = (*first + i as i64).clamp(0, i64::from(sh) - 1) as usize;
                let o = (sy * dw as usize + x) * 4;
                let wf = *wi as f32;
                for c in 0..4 {
                    acc[c] += wf * tmp[o + c];
                }
            }
            let a = acc[3].round().clamp(0.0, 255.0) as u8;
            let o = (dy * dw as usize + x) * 4;
            for c in 0..3 {
                out[o + c] = unpremultiply(acc[c].round().clamp(0.0, 255.0) as u8, a);
            }
            out[o + 3] = a;
        }
    }
    out
}

/// One axis of a separable resample: for each output index, the source index its taps start at
/// plus the (normalized) weights.
pub(crate) fn axis_weights(quality: ImageQuality, src_len: u32, dst_len: u32) -> Vec<(i64, Vec<f64>)> {
    let scale = f64::from(src_len) / f64::from(dst_len);
    (0..dst_len)
        .map(|d| {
            let center = (f64::from(d) + 0.5) * scale - 0.5;
            // Nearest ignores the scale: take the pixel the centre falls in (same as SVG's
            // `image-rendering="pixelated"`), so it stays blocky even when shrinking.
            if quality == ImageQuality::Nearest {
                return (center.round() as i64, vec![1.0]);
            }
            // Widening the kernel while minifying turns it into a prefilter.
            let filter_scale = scale.max(1.0);
            let support = if quality == ImageQuality::Bilinear {
                1.0
            } else {
                2.0
            };
            let radius = support * filter_scale;
            let first = (center - radius).ceil() as i64;
            let last = (center + radius).floor() as i64;
            let mut w: Vec<f64> = (first..=last)
                .map(|i| resample_kernel(quality, (i as f64 - center) / filter_scale))
                .collect();
            let sum: f64 = w.iter().sum();
            if sum != 0.0 {
                for v in &mut w {
                    *v /= sum;
                }
            }
            (first, w)
        })
        .collect()
}

/// The 1D reconstruction kernel: box (nearest), triangle (bilinear), Catmull-Rom (bicubic).
pub(crate) fn resample_kernel(quality: ImageQuality, t: f64) -> f64 {
    let x = t.abs();
    match quality {
        ImageQuality::Nearest => f64::from(x <= 0.5),
        ImageQuality::Bilinear => (1.0 - x).max(0.0),
        // Catmull-Rom with a = -0.5 — the "bicubic" image scalers use.
        ImageQuality::Bicubic => {
            if x < 1.0 {
                1.5 * x * x * x - 2.5 * x * x + 1.0
            } else if x < 2.0 {
                -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
            } else {
                0.0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premul_roundtrip_is_lossless_for_opaque() {
        for c in [0u8, 1, 127, 200, 255] {
            assert_eq!(unpremultiply(premul(c, 255), 255), c);
        }
        assert_eq!(unpremultiply(0, 0), 0, "全透明像素的分量固定为 0");
    }

    /// 缩小：2×2 全红 → 1×1 仍是不透明红（预乘空间插值不会把颜色洗淡）。
    #[test]
    fn downscale_keeps_opaque_colour() {
        let src = [255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255];
        let out = resize_rgba8(&src, 2, 2, 1, 1, ImageQuality::Bilinear);
        assert_eq!(out, vec![255, 0, 0, 255]);
    }

    /// 透明像素与不透明像素混合时不能出现"发黑的边缘"（预乘插值）。
    #[test]
    fn resample_interpolates_in_premultiplied_space() {
        // 左列不透明红，右列全透明。
        let src = [255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0];
        let out = resize_rgba8(&src, 2, 2, 1, 1, ImageQuality::Bilinear);
        // 结果仍是纯红（只是更透明），而不是被透明像素拉黑的暗红。
        assert_eq!(&out[0..3], &[255, 0, 0], "got {out:?}");
        assert!(out[3] > 0 && out[3] < 255, "alpha 应在中间值，got {out:?}");
    }

    #[test]
    fn nearest_ignores_the_scale() {
        // d = 0, scale = 10/3 → center = 0.5·10/3 − 0.5 = 1.167 → 最近像素 1，权重 1。
        let (first, w) = &axis_weights(ImageQuality::Nearest, 10, 3)[0];
        assert_eq!(*first, 1);
        assert_eq!(w, &vec![1.0]);
    }

    #[test]
    fn axis_weights_are_normalized() {
        for q in [
            ImageQuality::Bilinear,
            ImageQuality::Bicubic,
            ImageQuality::Nearest,
        ] {
            for (_, w) in axis_weights(q, 7, 13) {
                let sum: f64 = w.iter().sum();
                assert!((sum - 1.0).abs() < 1e-9, "{q:?} 权重未归一化: {sum}");
            }
        }
    }
}
