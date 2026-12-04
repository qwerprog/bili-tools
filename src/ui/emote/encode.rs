use base64::{Engine as _, engine::general_purpose};
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, RgbaImage};
use std::fmt::Write as _;
use std::io::Cursor;

pub const DEFAULT_CELL_W: u32 = 8;
pub const DEFAULT_CELL_H: u32 = 16;
const MAX_SIXEL_COLORS: usize = 64;
const ALPHA_OPAQUE_THRESHOLD: u8 = 128;
const KITTY_CHUNK_SIZE: usize = 4096;
const DIRECT_PNG_PASSTHROUGH_MAX_SIDE: u32 = 128;
const DIRECT_PNG_RESIZE_MAX_SIDE: u32 = 96;

/// Sixel 滚动输出行首预留一行序列，避免底行滚屏导致 `\x1b[s`/`\x1b[u` 位置偏移
pub const SIXEL_LINE_RESERVE: &str = "\n\x1b[1A";
/// Kitty Graphics 协议清除全部屏幕图像放置（`q=2` 静默抑制终端回包，末尾带 `;` 兼容全系列终端）
pub const KITTY_DELETE_ALL: &str = "\x1b_Ga=d,d=A,q=2;\x1b\\";
/// DEC 同步输出帧边界（减少 TUI 清图重绘闪烁，不支持的终端会自动忽略）
pub const SYNC_OUTPUT_BEGIN: &str = "\x1b[?2026h";
pub const SYNC_OUTPUT_END: &str = "\x1b[?2026l";

/// 终端单个字符单元格的像素宽高（通过 TIOCGWINSZ 计算）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellPixelSize {
    pub cell_w: u32,
    pub cell_h: u32,
}

impl Default for CellPixelSize {
    fn default() -> Self {
        Self {
            cell_w: DEFAULT_CELL_W,
            cell_h: DEFAULT_CELL_H,
        }
    }
}

impl CellPixelSize {
    /// 从 `TIOCGWINSZ` 返回的 `(cols, rows, xpixel, ypixel)` 计算单元格像素宽高；
    /// 当像素尺寸无效（如 `0x0`）时返回 `None`，便于调用方在多个来源间回退。
    pub fn try_from_winsize(cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> Option<Self> {
        if cols == 0 || rows == 0 {
            return None;
        }
        let cw = (xpixel / cols) as u32;
        let ch = (ypixel / rows) as u32;
        if cw < 4 || ch < 6 {
            return None;
        }
        Some(Self {
            cell_w: cw.min(128),
            cell_h: ch.min(256),
        })
    }

    /// 从 `TIOCGWINSZ` 返回的 `(cols, rows, xpixel, ypixel)` 计算单元格像素宽高（无效时回退安全默认值）
    #[cfg(test)]
    pub fn from_winsize(cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> Self {
        Self::try_from_winsize(cols, rows, xpixel, ypixel).unwrap_or_default()
    }

    /// 优先直接对 `STDOUT_FILENO` 调用 `TIOCGWINSZ` 获取实际输出终端的单元格像素尺寸，
    /// 避免在 PTY 包装或 `/dev/tty` 像素为 0 时被 `crossterm::terminal::window_size()` 误读控制终端；
    /// 若 stdout 未提供有效像素尺寸，再回退到 `crossterm::terminal::window_size()` 与默认值。
    pub fn detect() -> Self {
        if let Some(cell) = detect_stdout_winsize() {
            return cell;
        }
        if let Ok(ws) = crossterm::terminal::window_size()
            && let Some(cell) = Self::try_from_winsize(ws.columns, ws.rows, ws.width, ws.height)
        {
            return cell;
        }
        Self::default()
    }

    /// 单个 `2 列 × 1 行` 表情允许占据的最大像素包围盒 `(2 * cell_w, cell_h)`
    pub fn max_emote_box(self) -> (u32, u32) {
        (
            self.cell_w.saturating_mul(2).clamp(8, 256),
            self.cell_h.clamp(8, 256),
        )
    }

    /// 正方形表情等比缩放边长上限 `min(2 * cell_w, cell_h)`
    #[cfg(test)]
    pub fn square_limit(self) -> u32 {
        let (max_w, max_h) = self.max_emote_box();
        max_w.min(max_h)
    }
}

#[cfg(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ),
    target_os = "macos"
))]
fn detect_stdout_winsize() -> Option<CellPixelSize> {
    use std::ffi::c_int;

    #[repr(C)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(all(target_os = "linux", target_env = "musl"))]
    type IoctlReq = c_int;
    #[cfg(not(all(target_os = "linux", target_env = "musl")))]
    type IoctlReq = std::ffi::c_ulong;

    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: IoctlReq = 0x5413;
    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: IoctlReq = 0x4008_7468;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: IoctlReq, ...) -> c_int;
    }

    let mut ws = Winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `ws` 为合法可写 `winsize` 结构体，内核 `TIOCGWINSZ` 仅向其写入终端行列与像素尺寸。
    let rc = unsafe { ioctl(1, TIOCGWINSZ, &mut ws) };
    if rc == 0 {
        CellPixelSize::try_from_winsize(ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel)
    } else {
        None
    }
}

#[cfg(not(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ),
    target_os = "macos"
)))]
fn detect_stdout_winsize() -> Option<CellPixelSize> {
    None
}

/// 预乘 Alpha 后执行高质量重采样再反预乘，避免透明边缘 PNG 缩小后与 `[0,0,0,0]` 混色产生黑边晕环
pub(crate) fn resize_rgba_premultiplied(src: &RgbaImage, tw: u32, th: u32) -> RgbaImage {
    if src.width() == tw && src.height() == th {
        return src.clone();
    }
    let mut premul = RgbaImage::new(src.width(), src.height());
    for (dst_px, src_px) in premul.pixels_mut().zip(src.pixels()) {
        let a = src_px[3] as u32;
        if a == 0 {
            *dst_px = image::Rgba([0, 0, 0, 0]);
        } else if a == 255 {
            *dst_px = *src_px;
        } else {
            let r = ((src_px[0] as u32 * a + 127) / 255) as u8;
            let g = ((src_px[1] as u32 * a + 127) / 255) as u8;
            let b = ((src_px[2] as u32 * a + 127) / 255) as u8;
            *dst_px = image::Rgba([r, g, b, src_px[3]]);
        }
    }

    let mut resized = image::imageops::resize(&premul, tw, th, FilterType::Lanczos3);
    for px in resized.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    resized
}

/// 等比计算缩放后目标像素尺寸，严格限制在 `(max_w, max_h)` 内（正方形图片结果严格等于 `min(max_w, max_h)`）
pub fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (1, 1);
    }
    if src_w == src_h {
        let side = max_w.min(max_h).max(1);
        return (side, side);
    }
    let scale_w = max_w as f64 / src_w as f64;
    let scale_h = max_h as f64 / src_h as f64;
    let scale = scale_w.min(scale_h);
    let out_w = ((src_w as f64 * scale).floor() as u32).clamp(1, max_w);
    let out_h = ((src_h as f64 * scale).floor() as u32).clamp(1, max_h);
    (out_w, out_h)
}

#[derive(Debug, Clone, Copy)]
struct ColorCount {
    r: u8,
    g: u8,
    b: u8,
    count: u32,
}

fn quantize_median_cut(rgba: &RgbaImage, max_colors: usize) -> Vec<[u8; 3]> {
    let mut freq: std::collections::HashMap<[u8; 3], u32> = std::collections::HashMap::new();
    for px in rgba.pixels() {
        if px[3] < ALPHA_OPAQUE_THRESHOLD {
            continue;
        }
        *freq.entry([px[0], px[1], px[2]]).or_insert(0) += 1;
    }
    if freq.is_empty() {
        return Vec::new();
    }

    let mut entries: Vec<ColorCount> = freq
        .into_iter()
        .map(|([r, g, b], count)| ColorCount { r, g, b, count })
        .collect();
    // 按 RGB 确定性排序，确保同一图像每次生成完全一致的调色板与 Sixel 序列
    entries.sort_unstable_by_key(|c| (c.r, c.g, c.b));

    if entries.len() <= max_colors {
        return entries.into_iter().map(|c| [c.r, c.g, c.b]).collect();
    }

    let mut boxes: Vec<Vec<ColorCount>> = vec![entries];

    while boxes.len() < max_colors {
        // 挑选通道跨度最大且包含多于 1 种颜色的盒子进行中位数切分
        let split_target = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.len() > 1)
            .max_by_key(|(_, b)| {
                let (r_span, g_span, b_span) = channel_spans(b);
                let max_span = r_span.max(g_span).max(b_span) as u64;
                let total_weight: u64 = b.iter().map(|c| c.count as u64).sum();
                (max_span, total_weight)
            })
            .map(|(idx, _)| idx);

        let Some(idx) = split_target else {
            break;
        };

        let mut bucket = boxes.swap_remove(idx);
        let (r_span, g_span, b_span) = channel_spans(&bucket);
        if r_span >= g_span && r_span >= b_span {
            bucket.sort_unstable_by_key(|c| (c.r, c.g, c.b));
        } else if g_span >= b_span {
            bucket.sort_unstable_by_key(|c| (c.g, c.r, c.b));
        } else {
            bucket.sort_unstable_by_key(|c| (c.b, c.g, c.r));
        }

        let total: u64 = bucket.iter().map(|c| c.count as u64).sum();
        let half = total / 2;
        let mut acc = 0u64;
        let mut split_at = 1usize;
        for (i, c) in bucket.iter().enumerate() {
            acc += c.count as u64;
            if acc >= half {
                split_at = (i + 1).clamp(1, bucket.len() - 1);
                break;
            }
        }
        let right = bucket.split_off(split_at);
        boxes.push(bucket);
        boxes.push(right);
    }

    let mut palette: Vec<[u8; 3]> = boxes
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| {
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut sum_w = 0u64;
            for c in b {
                let w = c.count as u64;
                sum_r += c.r as u64 * w;
                sum_g += c.g as u64 * w;
                sum_b += c.b as u64 * w;
                sum_w += w;
            }
            let w = sum_w.max(1);
            [
                ((sum_r + w / 2) / w) as u8,
                ((sum_g + w / 2) / w) as u8,
                ((sum_b + w / 2) / w) as u8,
            ]
        })
        .collect();
    palette.sort_unstable();
    palette.dedup();
    palette
}

fn channel_spans(bucket: &[ColorCount]) -> (u8, u8, u8) {
    let (mut r_min, mut r_max) = (255u8, 0u8);
    let (mut g_min, mut g_max) = (255u8, 0u8);
    let (mut b_min, mut b_max) = (255u8, 0u8);
    for c in bucket {
        r_min = r_min.min(c.r);
        r_max = r_max.max(c.r);
        g_min = g_min.min(c.g);
        g_max = g_max.max(c.g);
        b_min = b_min.min(c.b);
        b_max = b_max.max(c.b);
    }
    (r_max - r_min, g_max - g_min, b_max - b_min)
}

#[inline]
fn to_sixel_pct(channel: u8) -> u8 {
    ((channel as u32 * 100 + 127) / 255) as u8
}

#[inline]
fn nearest_palette_idx(rgb: [u8; 3], palette: &[[u8; 3]]) -> usize {
    let mut best_idx = 0usize;
    let mut best_dist = u64::MAX;
    for (idx, p) in palette.iter().enumerate() {
        let dr = rgb[0] as i64 - p[0] as i64;
        let dg = rgb[1] as i64 - p[1] as i64;
        let db = rgb[2] as i64 - p[2] as i64;
        // 感知加权 RGB 距离（绿色权重更高，更贴近人眼色差敏感度）
        let dist = (2 * dr * dr + 4 * dg * dg + 3 * db * db) as u64;
        if dist < best_dist {
            best_dist = dist;
            best_idx = idx;
            if dist == 0 {
                break;
            }
        }
    }
    best_idx
}

fn push_sixel_rle(out: &mut String, masks: &[u8]) {
    // P2=1 透明模式下，行尾的 0 掩码（'?'）完全无需输出，缩短转义序列体积
    let effective_len = masks
        .iter()
        .rposition(|&m| m != 0)
        .map(|pos| pos + 1)
        .unwrap_or(0);
    if effective_len == 0 {
        return;
    }

    let mut i = 0usize;
    while i < effective_len {
        let m = masks[i];
        let mut run = 1usize;
        while i + run < effective_len && masks[i + run] == m {
            run += 1;
        }
        let ch = (0x3F + (m & 0x3F)) as char;
        if run >= 4 {
            let _ = write!(out, "!{run}{ch}");
        } else {
            for _ in 0..run {
                out.push(ch);
            }
        }
        i += run;
    }
}

/// 纯 Rust 将 RGBA 图像编码为透明背景 (`P2=1`) + 精确光栅尺寸 (`"1;1;W;H`) 的 Sixel 原始序列（默认最多 64 色）
pub fn encode_sixel_raw(rgba: &RgbaImage) -> String {
    encode_sixel_raw_with_colors(rgba, MAX_SIXEL_COLORS)
}

/// 纯 Rust 将 RGBA 图像编码为透明背景 (`P2=1`) + 精确光栅尺寸 (`"1;1;W;H`) 的 Sixel 原始序列，
/// 支持指定调色板上限（最多 255 色，保证寄存器 `#1..=#255` 兼容所有标准 Sixel 终端）。
pub fn encode_sixel_raw_with_colors(rgba: &RgbaImage, max_colors: usize) -> String {
    let w = rgba.width() as usize;
    let h = rgba.height() as usize;
    let mut out = String::with_capacity((w * h / 2).max(256));

    // P1=0 (由光栅属性覆盖为 1:1), P2=1 (透明背景，不覆写未绘制像素), P3=0
    let _ = write!(out, "\x1bP0;1;0q\"1;1;{w};{h}");

    if w == 0 || h == 0 {
        out.push_str("\x1b\\");
        return out;
    }

    let palette_cap = max_colors.clamp(2, 255);
    let raw_palette = quantize_median_cut(rgba, palette_cap);
    if raw_palette.is_empty() {
        out.push_str("\x1b\\");
        return out;
    }

    // 合并量化到同一 Sixel 百分比元组 (0..=100) 的调色板颜色
    let mut palette_rgb: Vec<[u8; 3]> = Vec::with_capacity(raw_palette.len());
    let mut palette_pct: Vec<[u8; 3]> = Vec::with_capacity(raw_palette.len());
    for rgb in raw_palette {
        let pct = [
            to_sixel_pct(rgb[0]),
            to_sixel_pct(rgb[1]),
            to_sixel_pct(rgb[2]),
        ];
        if !palette_pct.contains(&pct) {
            palette_rgb.push(rgb);
            palette_pct.push(pct);
        }
    }

    // 预映射整图像素索引（None 表示透明像素）；大图启用 15-bit 懒加载查找表加速百倍
    let mut indexed: Vec<Option<u16>> = vec![None; w * h];
    let mut color_used = vec![false; palette_rgb.len()];
    let use_lut = w.saturating_mul(h) > 4096;
    let mut lut = if use_lut {
        vec![u16::MAX; 32 * 32 * 32]
    } else {
        Vec::new()
    };

    for y in 0..h {
        let row_off = y * w;
        for x in 0..w {
            let px = rgba.get_pixel(x as u32, y as u32);
            if px[3] < ALPHA_OPAQUE_THRESHOLD {
                continue;
            }
            let idx = if use_lut {
                let r5 = (px[0] >> 3) as usize;
                let g5 = (px[1] >> 3) as usize;
                let b5 = (px[2] >> 3) as usize;
                let key = (r5 << 10) | (g5 << 5) | b5;
                let cached = lut[key];
                if cached != u16::MAX {
                    cached as usize
                } else {
                    let center = [
                        ((r5 << 3) | 4) as u8,
                        ((g5 << 3) | 4) as u8,
                        ((b5 << 3) | 4) as u8,
                    ];
                    let found = nearest_palette_idx(center, &palette_rgb);
                    lut[key] = found as u16;
                    found
                }
            } else {
                nearest_palette_idx([px[0], px[1], px[2]], &palette_rgb)
            };
            indexed[row_off + x] = Some(idx as u16);
            color_used[idx] = true;
        }
    }

    // 寄存器编号从 #1 开始，避免极少数老旧终端对 #0 的背景语义差异
    for (idx, pct) in palette_pct.iter().enumerate() {
        if color_used[idx] {
            let reg = idx + 1;
            let _ = write!(out, "#{reg};2;{};{};{}", pct[0], pct[1], pct[2]);
        }
    }

    let num_bands = h.div_ceil(6);
    let last_non_empty_band = (0..num_bands).rev().find(|&band| {
        let y0 = band * 6;
        let y1 = (y0 + 6).min(h);
        (y0..y1).any(|y| indexed[y * w..(y + 1) * w].iter().any(Option::is_some))
    });
    let Some(last_band) = last_non_empty_band else {
        out.push_str("\x1b\\");
        return out;
    };

    // 单遍扫描每个 6 行 band 构建各色位图，避免大图多色场景 O(bands * colors * w) 重复扫行
    let mut color_to_slot = vec![usize::MAX; palette_rgb.len()];
    let mut band_slots: Vec<(usize, usize)> = Vec::with_capacity(palette_rgb.len());
    let mut slot_masks: Vec<Vec<u8>> = Vec::new();

    for band in 0..=last_band {
        let y0 = band * 6;
        let y1 = (y0 + 6).min(h);

        band_slots.clear();
        for (bit, y) in (y0..y1).enumerate() {
            let bit_mask = 1u8 << bit;
            let row = &indexed[y * w..(y + 1) * w];
            for (x, cell) in row.iter().enumerate() {
                if let Some(c) = *cell {
                    let cu = c as usize;
                    let slot = if color_to_slot[cu] != usize::MAX {
                        color_to_slot[cu]
                    } else {
                        let s = band_slots.len();
                        color_to_slot[cu] = s;
                        band_slots.push((cu, s));
                        if s >= slot_masks.len() {
                            slot_masks.push(vec![0u8; w]);
                        }
                        s
                    };
                    slot_masks[slot][x] |= bit_mask;
                }
            }
        }

        // 按寄存器顺序确定性输出
        band_slots.sort_unstable_by_key(|&(color_idx, _)| color_idx);

        for (ci, &(color_idx, slot)) in band_slots.iter().enumerate() {
            let reg = color_idx + 1;
            let _ = write!(out, "#{reg}");
            push_sixel_rle(&mut out, &slot_masks[slot]);
            if ci + 1 < band_slots.len() {
                out.push('$');
            }
            slot_masks[slot].fill(0);
            color_to_slot[color_idx] = usize::MAX;
        }

        if band < last_band {
            out.push('-');
        }
    }

    out.push_str("\x1b\\");
    out
}

/// 将 PNG 字节流按终端单元格尺寸缩放并编码为单行内联 `2×1` Sixel 序列：
/// `\x1b[s` + 透明背景 Sixel + `\x1b[u\x1b[2C`（不输出隐藏光标序列，避免闪烁）
pub fn encode_sixel_inline(png_bytes: &[u8], cell: CellPixelSize) -> Option<String> {
    let img = image::load_from_memory(png_bytes).ok()?;
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let (max_w, max_h) = cell.max_emote_box();
    let (tw, th) = fit_dimensions(src_w, src_h, max_w, max_h);
    let rgba = resize_rgba_premultiplied(&img.to_rgba8(), tw, th);
    let sixel = encode_sixel_raw(&rgba);
    let mut inline = String::with_capacity(sixel.len() + 16);
    inline.push_str("\x1b[s");
    inline.push_str(&sixel);
    inline.push_str("\x1b[u\x1b[2C");
    Some(inline)
}

/// 在已编码的内联 Sixel 序列步骤 1 (`\x1b[s`) 后、步骤 2 (`\x1bP...`) 前垫入一个隐身 2 列占位字符再归位：
/// `\x1b[s\x1b[8m{placeholder}\x1b[28m\x1b[u\x1bP...\x1b\\\x1b[u\x1b[2C`
/// - 使 `foot` 等终端用鼠标划选整行（含行尾表情）时能够连续选中占位字符并复制出对应 Emoji
/// - SGR 8 仅隐藏前景字形并保留单元格背景色，TUI 选中高亮条依然可从透明表情底部透出
pub fn with_sixel_placeholder(sixel_inline: &str, placeholder: char) -> String {
    if let Some(rest) = sixel_inline.strip_prefix("\x1b[s") {
        format!("\x1b[s\x1b[8m{placeholder}\x1b[28m\x1b[u{rest}")
    } else {
        sixel_inline.to_string()
    }
}

fn prepare_png_for_direct_protocol(png_bytes: &[u8]) -> Option<Vec<u8>> {
    if png_bytes.is_empty() {
        return None;
    }
    let img = image::load_from_memory(png_bytes).ok()?;
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let is_png = png_bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    if is_png
        && src_w <= DIRECT_PNG_PASSTHROUGH_MAX_SIDE
        && src_h <= DIRECT_PNG_PASSTHROUGH_MAX_SIDE
    {
        return Some(png_bytes.to_vec());
    }

    let (tw, th) = fit_dimensions(
        src_w,
        src_h,
        DIRECT_PNG_RESIZE_MAX_SIDE,
        DIRECT_PNG_RESIZE_MAX_SIDE,
    );
    let resized = resize_rgba_premultiplied(&img.to_rgba8(), tw, th);
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(resized)
        .write_to(&mut buf, ImageFormat::Png)
        .ok()?;
    Some(buf.into_inner())
}

/// Kitty Graphics 协议内联编码：`a=T,f=100,c=2,r=1,q=2`，base64 按 4096 字节分块（`m=1` / `m=0`）
pub fn encode_kitty_inline(png_bytes: &[u8]) -> Option<String> {
    let normalized = prepare_png_for_direct_protocol(png_bytes)?;
    Some(encode_kitty_chunks_from_png(&normalized))
}

/// 直接对已确认的 PNG 字节执行 Kitty 分块编码（供单测覆盖 >4096 字节分块边界）
pub(crate) fn encode_kitty_chunks_from_png(png_bytes: &[u8]) -> String {
    let b64 = general_purpose::STANDARD.encode(png_bytes);
    let bytes = b64.as_bytes();
    let total_chunks = bytes.len().div_ceil(KITTY_CHUNK_SIZE).max(1);
    let mut out = String::with_capacity(b64.len() + total_chunks * 40);

    for (idx, chunk) in bytes.chunks(KITTY_CHUNK_SIZE).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let more = if is_last { 0 } else { 1 };
        let chunk_str = std::str::from_utf8(chunk).expect("base64 is valid ASCII");
        if idx == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,c=2,r=1,q=2,m={more};{chunk_str}\x1b\\"
            );
        } else {
            let _ = write!(out, "\x1b_Gq=2,m={more};{chunk_str}\x1b\\");
        }
    }
    out
}

/// iTerm2 OSC 1337 内联协议编码：`\x1b]1337;File=inline=1;width=2;height=1:<base64>\x07`
pub fn encode_iterm2_inline(png_bytes: &[u8]) -> Option<String> {
    let normalized = prepare_png_for_direct_protocol(png_bytes)?;
    let b64 = general_purpose::STANDARD.encode(&normalized);
    Some(format!(
        "\x1b]1337;File=inline=1;width=2;height=1:{b64}\x07"
    ))
}

/// Kitty Graphics 协议多行块级编码：`a=T,f=100,c={cols},r={rows},C=1,q=2`（`C=1` 不移动光标，4096 字节分块）
pub fn encode_kitty_block_from_png(png_bytes: &[u8], cols: usize, rows: usize) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let b64 = general_purpose::STANDARD.encode(png_bytes);
    let bytes = b64.as_bytes();
    let total_chunks = bytes.len().div_ceil(KITTY_CHUNK_SIZE).max(1);
    let mut out = String::with_capacity(b64.len() + total_chunks * 48);

    for (idx, chunk) in bytes.chunks(KITTY_CHUNK_SIZE).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let more = if is_last { 0 } else { 1 };
        let chunk_str = std::str::from_utf8(chunk).expect("base64 is valid ASCII");
        if idx == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,c={cols},r={rows},C=1,q=2,m={more};{chunk_str}\x1b\\"
            );
        } else {
            let _ = write!(out, "\x1b_Gq=2,m={more};{chunk_str}\x1b\\");
        }
    }
    out
}

/// iTerm2 OSC 1337 多行块级编码：`\x1b]1337;File=inline=1;width={cols};height={rows};preserveAspectRatio=1:<base64>\x07`
pub fn encode_iterm2_block(image_bytes: &[u8], cols: usize, rows: usize) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let b64 = general_purpose::STANDARD.encode(image_bytes);
    format!("\x1b]1337;File=inline=1;width={cols};height={rows};preserveAspectRatio=1:{b64}\x07")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::Rgba;

    pub(crate) fn make_test_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                if (x + y) % 3 == 0 {
                    // 透明像素
                    img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                } else {
                    let r = ((x * 255) / w.max(1)) as u8;
                    let g = ((y * 255) / h.max(1)) as u8;
                    let b = (((x + y) * 127) / (w + h).max(1)) as u8;
                    img.put_pixel(x, y, Rgba([r, g, b, 255]));
                }
            }
        }
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn cell_pixel_size_and_fit_dimensions_stay_strictly_within_2x1_cell() {
        // 典型 foot 终端：1920x1080, 160x45 -> cell_w=12, cell_h=24 -> min(24, 24) = 24
        let c1 = CellPixelSize::from_winsize(160, 45, 1920, 1080);
        assert_eq!(c1, CellPixelSize { cell_w: 12, cell_h: 24 });
        assert_eq!(c1.square_limit(), 24);
        assert_eq!(fit_dimensions(160, 160, 24, 24), (24, 24));

        // 窄字形 cell_w=9, cell_h=20 -> 2*cell_w=18 < cell_h=20 -> 正方形缩至 18x18，绝不超出 2 列
        let c2 = CellPixelSize::from_winsize(100, 30, 900, 600);
        assert_eq!(c2, CellPixelSize { cell_w: 9, cell_h: 20 });
        assert_eq!(c2.square_limit(), 18);
        assert_eq!(fit_dimensions(200, 200, 18, 20), (18, 18));

        // 宽字形 cell_w=12, cell_h=20 -> 2*cell_w=24 > cell_h=20 -> 正方形缩至 20x20，绝不超出 1 行
        let c3 = CellPixelSize::from_winsize(100, 30, 1200, 600);
        assert_eq!(c3.square_limit(), 20);
        assert_eq!(fit_dimensions(200, 200, 24, 20), (20, 20));

        // 非正方形宽表情 (2:1) 充分利用 2x1 盒子
        assert_eq!(fit_dimensions(200, 100, 24, 20), (24, 12));

        // 无效 TIOCGWINSZ (0 像素) 自动回退到安全默认值
        assert_eq!(
            CellPixelSize::from_winsize(80, 24, 0, 0),
            CellPixelSize::default()
        );
    }

    #[test]
    fn sixel_inline_uses_transparent_p2_1_exact_raster_and_cursor_sequence_without_cursor_hide() {
        let png = make_test_png(64, 64);
        let cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };
        let seq = encode_sixel_inline(&png, cell).expect("sixel encode should succeed");

        // 严格遵守：保存光标 -> P2=1 透明 Sixel -> 恢复光标并固定右移 2 列
        assert!(seq.starts_with("\x1b[s\x1bP0;1;0q\"1;1;20;20"));
        assert!(seq.ends_with("\x1b\\\x1b[u\x1b[2C"));
        // 严禁夹带隐藏/恢复光标序列，避免闪烁
        assert!(!seq.contains("\x1b[?25l"));
        assert!(!seq.contains("\x1b[?25h"));

        // 带隐身 2 列占位字符版本（支持鼠标划选与选中背景透出）
        let ph_seq = with_sixel_placeholder(&seq, '🐶');
        assert!(ph_seq.starts_with("\x1b[s\x1b[8m🐶\x1b[28m\x1b[u\x1bP0;1;0q"));
        assert!(ph_seq.ends_with("\x1b\\\x1b[u\x1b[2C"));
    }

    #[test]
    fn sixel_handles_fully_transparent_and_corrupt_images_gracefully() {
        let transparent = RgbaImage::from_pixel(16, 16, Rgba([0, 0, 0, 0]));
        let raw = encode_sixel_raw(&transparent);
        assert_eq!(raw, "\x1bP0;1;0q\"1;1;16;16\x1b\\");

        // 损坏的字节流返回 None 触发文本降级，绝不 panic
        assert!(encode_sixel_inline(b"not a png", CellPixelSize::default()).is_none());
        assert!(encode_kitty_inline(b"not a png").is_none());
        assert!(encode_iterm2_inline(b"not a png").is_none());
    }

    #[test]
    fn kitty_inline_chunks_at_4096_bytes_with_m1_and_m0() {
        // 小图单块：m=0
        let small = make_test_png(16, 16);
        let small_seq = encode_kitty_inline(&small).unwrap();
        assert!(small_seq.starts_with("\x1b_Ga=T,f=100,c=2,r=1,q=2,m=0;"));
        assert!(small_seq.ends_with("\x1b\\"));
        assert_eq!(small_seq.matches("\x1b_G").count(), 1);

        // 大图多块（> 4096 base64 字节）：首块 m=1，中间块 m=1，末块 m=0
        let big_bytes = vec![0xABu8; 7000]; // base64 ~9336 bytes -> 3 chunks (4096, 4096, 1144)
        let multi = encode_kitty_chunks_from_png(&big_bytes);
        let chunks: Vec<&str> = multi.split("\x1b\\").filter(|s| !s.is_empty()).collect();
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].starts_with("\x1b_Ga=T,f=100,c=2,r=1,q=2,m=1;"));
        assert!(chunks[1].starts_with("\x1b_Gq=2,m=1;"));
        assert!(chunks[2].starts_with("\x1b_Gq=2,m=0;"));

        // 重组 base64 必须与原字节完全一致
        let reassembled: String = chunks
            .iter()
            .map(|c| c.split_once(';').unwrap().1)
            .collect();
        let decoded = general_purpose::STANDARD.decode(&reassembled).unwrap();
        assert_eq!(decoded, big_bytes);
    }

    #[test]
    fn iterm2_inline_matches_osc_1337_spec() {
        let png = make_test_png(24, 24);
        let seq = encode_iterm2_inline(&png).unwrap();
        assert!(seq.starts_with("\x1b]1337;File=inline=1;width=2;height=1:"));
        assert!(seq.ends_with('\x07'));
        let b64 = &seq["\x1b]1337;File=inline=1;width=2;height=1:".len()..seq.len() - 1];
        let decoded = general_purpose::STANDARD.decode(b64).unwrap();
        assert!(decoded.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn premultiplied_resize_avoids_black_halo_and_trims_trailing_empty_sixel_bands() {
        // 构造纯黄中心 + 透明黑底 [0,0,0,0] 的图像（模拟 B 站小黄脸圆边）
        let mut src = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
        for y in 8..40 {
            for x in 8..56 {
                src.put_pixel(x, y, Rgba([255, 220, 40, 255]));
            }
        }
        let resized = resize_rgba_premultiplied(&src, 20, 20);
        // 所有保留的不透明像素（alpha >= 128）应保持亮黄色，绝不被透明黑 [0,0,0,0] 染黑
        let mut saw_opaque = false;
        for px in resized.pixels() {
            if px[3] >= ALPHA_OPAQUE_THRESHOLD {
                saw_opaque = true;
                assert!(
                    px[0] >= 220 && px[1] >= 180,
                    "premultiplied resize produced dark fringe pixel: {:?}",
                    px
                );
            }
        }
        assert!(saw_opaque);

        // 下半部分完全透明时，不应输出尾部多余空 band `-`
        let raw = encode_sixel_raw(&resized);
        assert!(raw.starts_with("\x1bP0;1;0q\"1;1;20;20"));
        assert!(!raw.ends_with("-\x1b\\"), "should not emit trailing empty band '-': {raw}");
        assert!(KITTY_DELETE_ALL.ends_with(";\x1b\\"));
    }
}
