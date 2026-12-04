use crate::api::client::DEFAULT_USER_AGENT;
use crate::ui::emote::encode::{
    CellPixelSize, encode_iterm2_block, encode_kitty_block_from_png, encode_sixel_raw_with_colors,
    resize_rgba_premultiplied,
};
use crate::ui::emote::{
    EmoteProtocol, TerminalEnv, normalize_emote_url, resolve_effective_protocol, url_sha256_hex,
};
use image::{GenericImageView, ImageFormat, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Cursor, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

const IMAGE_HTTP_TIMEOUT_SECS: u64 = 10;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_PREFETCH_WORKERS: usize = 6;
const MAX_BLOCK_SIXEL_COLORS: usize = 255;
const MAX_DIRECT_PROTOCOL_SIDE_PX: u32 = 1024;
const THUMBNAIL_BFS_WIDTH_PX: u32 = 480;
const MODAL_HD_BFS_WIDTH_PX: u32 = 1080;
const STRIP_IMAGE_GAP_COLS: usize = 2;

/// 块级终端图片渲染规格（用于区分列表缩略图与 TUI 弹窗高清预览）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageFitSpec {
    pub max_cols: usize,
    pub max_rows: usize,
    pub allow_upscale: bool,
    pub prefer_hd: bool,
}

impl ImageFitSpec {
    /// 评论列表缩略图规格：不放大原图、优先拉取 480w 缩略图
    pub fn comment_thumbnail(max_cols: usize, max_rows: usize) -> Self {
        Self {
            max_cols: max_cols.max(4),
            max_rows: max_rows.max(2),
            allow_upscale: false,
            prefer_hd: false,
        }
    }

    /// TUI 居中大图预览规格：优先拉取 1080w 高清图，适度放大小图至多 2 倍以看清文字
    pub fn modal_preview(max_cols: usize, max_rows: usize) -> Self {
        Self {
            max_cols: max_cols.max(8),
            max_rows: max_rows.max(4),
            allow_upscale: true,
            prefer_hd: true,
        }
    }

    fn tier_tag(self) -> &'static str {
        if self.prefer_hd { "hd" } else { "thumb" }
    }

    fn bfs_target_width(self) -> u32 {
        if self.prefer_hd {
            MODAL_HD_BFS_WIDTH_PX
        } else {
            THUMBNAIL_BFS_WIDTH_PX
        }
    }
}

/// 已经按终端协议与单元格尺寸编码好的多行块级图像
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedBlockImage {
    pub seq: String,
    pub cols: usize,
    pub rows: usize,
    pub src_w: u32,
    pub src_h: u32,
    pub is_sixel: bool,
}

/// 根据源图像素尺寸、目标行列上限与终端单元格像素尺寸，等比计算目标占据行列与绘制像素 `(cols, rows, px_w, px_h)`
pub fn fit_image_cells(
    src_w: u32,
    src_h: u32,
    max_cols: usize,
    max_rows: usize,
    cell: CellPixelSize,
    allow_upscale: bool,
) -> (usize, usize, u32, u32) {
    let max_cols = max_cols.max(1);
    let max_rows = max_rows.max(1);
    if src_w == 0 || src_h == 0 {
        return (1, 1, cell.cell_w.max(1), cell.cell_h.max(1));
    }

    let cw = cell.cell_w.max(1);
    let ch = cell.cell_h.max(1);
    let box_px_w = (max_cols as u32).saturating_mul(cw).max(1);
    let box_px_h = (max_rows as u32).saturating_mul(ch).max(1);

    let raw_scale = (box_px_w as f64 / src_w as f64).min(box_px_h as f64 / src_h as f64);
    let scale = if allow_upscale {
        raw_scale.min(2.0)
    } else {
        raw_scale.min(1.0)
    };

    let px_w = ((src_w as f64 * scale).round() as u32).clamp(1, box_px_w);
    let px_h = ((src_h as f64 * scale).round() as u32).clamp(1, box_px_h);
    let cols = (px_w.div_ceil(cw) as usize).clamp(1, max_cols);
    let rows = (px_h.div_ceil(ch) as usize).clamp(1, max_rows);
    (cols, rows, px_w, px_h)
}

/// 若为 B 站 BFS 图床地址（不含 `@` 与 `?`），构造按需宽度缩略图 URL（PNG 保透明，其余转 JPEG 省 8× 流量）
pub fn hdslb_thumbnail_url(url: &str, max_width_px: u32) -> Option<String> {
    if max_width_px == 0 || url.contains('@') || url.contains('?') {
        return None;
    }
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = after_scheme.split_once('/')?;
    let is_hdslb = host.eq_ignore_ascii_case("i0.hdslb.com")
        || host.eq_ignore_ascii_case("i1.hdslb.com")
        || host.eq_ignore_ascii_case("i2.hdslb.com")
        || host.eq_ignore_ascii_case("s1.hdslb.com");
    if !is_hdslb || !path.starts_with("bfs/") {
        return None;
    }
    let ext = if path.to_ascii_lowercase().ends_with(".png") {
        "png"
    } else {
        "jpg"
    };
    Some(format!("{url}@{max_width_px}w.{ext}"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "image cache path missing parent",
        ));
    };
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    let _ = tmp.persist(path);
    Ok(())
}

fn fetch_image_bytes_once(url: &str) -> Option<Vec<u8>> {
    let resp = minreq::get(url)
        .with_timeout(IMAGE_HTTP_TIMEOUT_SECS)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Referer", "https://www.bilibili.com/")
        .send()
        .ok()?;
    if !(200..300).contains(&resp.status_code) {
        return None;
    }
    let bytes = resp.into_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    Some(bytes)
}

fn download_image_for_spec(url: &str, spec: ImageFitSpec) -> Option<Vec<u8>> {
    if let Some(thumb_url) = hdslb_thumbnail_url(url, spec.bfs_target_width())
        && let Some(bytes) = fetch_image_bytes_once(&thumb_url)
        && image::load_from_memory(&bytes).is_ok()
    {
        return Some(bytes);
    }
    let bytes = fetch_image_bytes_once(url)?;
    if image::load_from_memory(&bytes).is_ok() {
        Some(bytes)
    } else {
        None
    }
}

fn encode_rgba_as_png(rgba: &RgbaImage) -> Option<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba.clone())
        .write_to(&mut buf, ImageFormat::Png)
        .ok()?;
    Some(buf.into_inner())
}

/// 将原始图像字节流按目标协议与行列规格编码为可直接在终端输出的块级图像
pub fn encode_block_image(
    raw_bytes: &[u8],
    protocol: EmoteProtocol,
    spec: ImageFitSpec,
    cell: CellPixelSize,
) -> Option<RenderedBlockImage> {
    if !protocol.is_graphical() || raw_bytes.is_empty() {
        return None;
    }
    let img = image::load_from_memory(raw_bytes).ok()?;
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let (cols, rows, px_w, px_h) = fit_image_cells(
        src_w,
        src_h,
        spec.max_cols,
        spec.max_rows,
        cell,
        spec.allow_upscale,
    );
    let src_rgba = img.to_rgba8();

    match protocol {
        EmoteProtocol::Sixel => {
            let resized = resize_rgba_premultiplied(&src_rgba, px_w, px_h);
            let seq = encode_sixel_raw_with_colors(&resized, MAX_BLOCK_SIXEL_COLORS);
            Some(RenderedBlockImage {
                seq,
                cols,
                rows,
                src_w,
                src_h,
                is_sixel: true,
            })
        }
        EmoteProtocol::Kitty => {
            // 将等比缩放后的图像居中贴到与 cols*cell_w × rows*cell_h 同比例的透明画布上，
            // 使 Kitty 的 c={cols},r={rows} 零拉伸变形，同时限制最大边长控制 base64 体积。
            let raw_canvas_w = (cols as u32).saturating_mul(cell.cell_w).max(px_w);
            let raw_canvas_h = (rows as u32).saturating_mul(cell.cell_h).max(px_h);
            let max_side = raw_canvas_w.max(raw_canvas_h);
            let cap_scale = if max_side > MAX_DIRECT_PROTOCOL_SIDE_PX {
                MAX_DIRECT_PROTOCOL_SIDE_PX as f64 / max_side as f64
            } else {
                1.0
            };
            let canvas_w = ((raw_canvas_w as f64 * cap_scale).round() as u32).max(1);
            let canvas_h = ((raw_canvas_h as f64 * cap_scale).round() as u32).max(1);
            let draw_w = ((px_w as f64 * cap_scale).round() as u32).clamp(1, canvas_w);
            let draw_h = ((px_h as f64 * cap_scale).round() as u32).clamp(1, canvas_h);

            let resized = resize_rgba_premultiplied(&src_rgba, draw_w, draw_h);
            let png_bytes = if draw_w == canvas_w && draw_h == canvas_h {
                encode_rgba_as_png(&resized)?
            } else {
                let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba([0, 0, 0, 0]));
                let off_x = (canvas_w - draw_w) / 2;
                let off_y = (canvas_h - draw_h) / 2;
                for y in 0..draw_h {
                    for x in 0..draw_w {
                        canvas.put_pixel(x + off_x, y + off_y, *resized.get_pixel(x, y));
                    }
                }
                encode_rgba_as_png(&canvas)?
            };
            let seq = encode_kitty_block_from_png(&png_bytes, cols, rows);
            Some(RenderedBlockImage {
                seq,
                cols,
                rows,
                src_w,
                src_h,
                is_sixel: false,
            })
        }
        EmoteProtocol::ITerm2 => {
            let max_side = px_w.max(px_h);
            let (draw_w, draw_h) = if max_side > MAX_DIRECT_PROTOCOL_SIDE_PX {
                let s = MAX_DIRECT_PROTOCOL_SIDE_PX as f64 / max_side as f64;
                (
                    ((px_w as f64 * s).round() as u32).max(1),
                    ((px_h as f64 * s).round() as u32).max(1),
                )
            } else {
                (px_w, px_h)
            };
            let resized = resize_rgba_premultiplied(&src_rgba, draw_w, draw_h);
            let png_bytes = encode_rgba_as_png(&resized)?;
            let seq = encode_iterm2_block(&png_bytes, cols, rows);
            Some(RenderedBlockImage {
                seq,
                cols,
                rows,
                src_w,
                src_h,
                is_sixel: false,
            })
        }
        EmoteProtocol::Text | EmoteProtocol::Plain => None,
    }
}

/// 将一组块级缩略图按终端可用宽度自动排布为一条或多条横向图像带，适合流水式终端输出：
/// - 每条图像带先打印 `strip_h` 行带缩进前缀的换行，既在底部预留滚屏空间、又保留树形连接线 `│ `
/// - 再用 `\r\x1b[{strip_h}A` 回到带顶、逐图 `\x1b[s ... \x1b[u\x1b[{adv}C` 精确定位
/// - 结束后 `\r\x1b[{strip_h}B` 准确落到图像带下方第 1 列
pub fn format_scrolling_image_strips(
    images: &[RenderedBlockImage],
    indent: &str,
    indent_width: usize,
    max_width: usize,
) -> String {
    if images.is_empty() {
        return String::new();
    }

    let max_width = max_width.max(4);
    let mut strips: Vec<Vec<&RenderedBlockImage>> = Vec::new();
    let mut cur_strip: Vec<&RenderedBlockImage> = Vec::new();
    let mut cur_w = 0usize;

    for img in images {
        let needed = if cur_strip.is_empty() {
            img.cols
        } else {
            STRIP_IMAGE_GAP_COLS + img.cols
        };
        if !cur_strip.is_empty() && cur_w + needed > max_width {
            strips.push(std::mem::take(&mut cur_strip));
            cur_w = 0;
        }
        if !cur_strip.is_empty() {
            cur_w += STRIP_IMAGE_GAP_COLS;
        }
        cur_w += img.cols;
        cur_strip.push(img);
    }
    if !cur_strip.is_empty() {
        strips.push(cur_strip);
    }

    let mut out = String::new();
    for strip in strips {
        let strip_h = strip.iter().map(|img| img.rows).max().unwrap_or(1).max(1);
        for _ in 0..strip_h {
            out.push_str(indent);
            out.push('\n');
        }
        let _ = write!(out, "\r\x1b[{strip_h}A");
        if indent_width > 0 {
            let _ = write!(out, "\x1b[{indent_width}C");
        }
        for (idx, img) in strip.iter().enumerate() {
            out.push_str("\x1b[s");
            out.push_str(&img.seq);
            out.push_str("\x1b[u");
            if idx + 1 < strip.len() {
                let adv = img.cols + STRIP_IMAGE_GAP_COLS;
                let _ = write!(out, "\x1b[{adv}C");
            }
        }
        let _ = write!(out, "\r\x1b[{strip_h}B");
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImageMemKey {
    url: String,
    spec: ImageFitSpec,
}

/// 线程安全的块级图片原图与编码结果双层缓存（内存 + 磁盘 `~/.cache/bit/images/`）
pub struct ImageStore {
    cache_dir: Option<PathBuf>,
    protocol: EmoteProtocol,
    cell: RwLock<CellPixelSize>,
    allow_network: bool,
    mem: RwLock<HashMap<ImageMemKey, Option<RenderedBlockImage>>>,
}

impl ImageStore {
    pub fn new(
        cache_dir: Option<PathBuf>,
        protocol: EmoteProtocol,
        cell: CellPixelSize,
        allow_network: bool,
    ) -> Self {
        Self {
            cache_dir,
            protocol,
            cell: RwLock::new(cell),
            allow_network,
            mem: RwLock::new(HashMap::new()),
        }
    }

    pub fn protocol(&self) -> EmoteProtocol {
        self.protocol
    }

    pub fn cell_size(&self) -> CellPixelSize {
        *self.cell.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 终端字号/窗口缩放时更新单元格像素尺寸；若尺寸发生变化则原子清空内存缓存并返回 `true`
    pub fn refresh_cell_size(&self, new_cell: CellPixelSize) -> bool {
        if !self.protocol.is_graphical() {
            return false;
        }
        let mut cell_guard = self.cell.write().unwrap_or_else(|e| e.into_inner());
        if *cell_guard == new_cell {
            return false;
        }
        *cell_guard = new_cell;
        self.mem.write().unwrap_or_else(|e| e.into_inner()).clear();
        true
    }

    fn proto_tag(&self) -> Option<&'static str> {
        match self.protocol {
            EmoteProtocol::Sixel => Some("sixel"),
            EmoteProtocol::Kitty => Some("kitty"),
            EmoteProtocol::ITerm2 => Some("iterm2"),
            EmoteProtocol::Text | EmoteProtocol::Plain => None,
        }
    }

    fn raw_cache_path(&self, url_hash: &str, spec: ImageFitSpec) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|root| root.join("raw").join(format!("{}_{url_hash}.img", spec.tier_tag())))
    }

    fn encoded_cache_path(
        &self,
        url_hash: &str,
        spec: ImageFitSpec,
        cell: CellPixelSize,
    ) -> Option<PathBuf> {
        let proto = self.proto_tag()?;
        let up_flag = if spec.allow_upscale { "u1" } else { "u0" };
        let subdir = format!(
            "{proto}_v1_{}x{}_{}x{}_{}_{up_flag}",
            cell.cell_w,
            cell.cell_h,
            spec.max_cols,
            spec.max_rows,
            spec.tier_tag()
        );
        self.cache_dir
            .as_ref()
            .map(|root| root.join("encoded").join(subdir).join(format!("{url_hash}.json")))
    }

    fn insert_mem_if_cell_matches(
        &self,
        key: ImageMemKey,
        value: Option<RenderedBlockImage>,
        expected_cell: CellPixelSize,
    ) -> bool {
        let cell_guard = self.cell.read().unwrap_or_else(|e| e.into_inner());
        if *cell_guard != expected_cell {
            return false;
        }
        self.mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, value);
        true
    }

    /// 纯内存查询（零磁盘 I/O、零网络、零转码，专供 TUI 渲染热路径）
    pub fn get_memory(&self, raw_url: &str, spec: ImageFitSpec) -> Option<RenderedBlockImage> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        let key = ImageMemKey { url, spec };
        self.mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .and_then(Clone::clone)
    }

    /// 检查该 `(url, spec)` 是否已经尝试加载过（无论成功还是已失败），避免 TUI 重复派发后台请求
    pub fn is_known_in_memory(&self, raw_url: &str, spec: ImageFitSpec) -> bool {
        let Some(url) = normalize_emote_url(raw_url) else {
            return true;
        };
        let key = ImageMemKey { url, spec };
        self.mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    /// 仅查内存与本地磁盘缓存（不发起网络请求）
    pub fn get_cached(&self, raw_url: &str, spec: ImageFitSpec) -> Option<RenderedBlockImage> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        let key = ImageMemKey {
            url: url.clone(),
            spec,
        };
        if let Some(entry) = self
            .mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return entry.clone();
        }

        let cell = self.cell_size();
        let hash = url_sha256_hex(&url);

        if let Some(enc_path) = self.encoded_cache_path(&hash, spec, cell)
            && let Ok(text) = fs::read_to_string(&enc_path)
            && let Ok(parsed) = serde_json::from_str::<RenderedBlockImage>(&text)
            && !parsed.seq.is_empty()
        {
            if self.insert_mem_if_cell_matches(key, Some(parsed.clone()), cell) {
                return Some(parsed);
            }
            return None;
        }

        // 若未命中编码缓存但存在原图缓存（含降级读取 hd 原图生成 thumb），进程内重编
        let raw_bytes = self
            .raw_cache_path(&hash, spec)
            .and_then(|p| fs::read(p).ok())
            .filter(|b| !b.is_empty())
            .or_else(|| {
                if !spec.prefer_hd {
                    let hd_spec = ImageFitSpec {
                        prefer_hd: true,
                        ..spec
                    };
                    self.raw_cache_path(&hash, hd_spec)
                        .and_then(|p| fs::read(p).ok())
                        .filter(|b| !b.is_empty())
                } else {
                    None
                }
            });

        if let Some(bytes) = raw_bytes {
            let encoded = encode_block_image(&bytes, self.protocol, spec, cell);
            if let Some(ref img) = encoded
                && let Some(enc_path) = self.encoded_cache_path(&hash, spec, cell)
                && let Ok(json_bytes) = serde_json::to_vec(img)
            {
                let _ = write_atomic(&enc_path, &json_bytes);
            }
            if self.insert_mem_if_cell_matches(key, encoded.clone(), cell) {
                return encoded;
            }
        }

        None
    }

    /// 拉取并编码单张图片（优先命中缓存，缺失时下载并写入原图与编码双层磁盘缓存）
    pub fn fetch_and_encode_one(
        &self,
        raw_url: &str,
        spec: ImageFitSpec,
    ) -> Option<RenderedBlockImage> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        if let Some(hit) = self.get_cached(&url, spec) {
            return Some(hit);
        }
        if self.is_known_in_memory(&url, spec) {
            return None;
        }
        let key = ImageMemKey {
            url: url.clone(),
            spec,
        };
        let cell_before = self.cell_size();
        if !self.allow_network {
            self.insert_mem_if_cell_matches(key, None, cell_before);
            return None;
        }

        let hash = url_sha256_hex(&url);
        let raw_bytes = match download_image_for_spec(&url, spec) {
            Some(b) => b,
            None => {
                self.insert_mem_if_cell_matches(key, None, cell_before);
                return None;
            }
        };

        // download_image_for_spec 已通过 image::load_from_memory 验证为合法图像，可安全落盘原图
        if let Some(raw_path) = self.raw_cache_path(&hash, spec) {
            let _ = write_atomic(&raw_path, &raw_bytes);
        }

        for _ in 0..3 {
            let cell = self.cell_size();
            let encoded = encode_block_image(&raw_bytes, self.protocol, spec, cell);
            if let Some(ref img) = encoded
                && let Some(enc_path) = self.encoded_cache_path(&hash, spec, cell)
                && let Ok(json_bytes) = serde_json::to_vec(img)
            {
                let _ = write_atomic(&enc_path, &json_bytes);
            }
            if self.insert_mem_if_cell_matches(key.clone(), encoded.clone(), cell) {
                return encoded;
            }
        }
        None
    }

    /// 并发预取一批未命中缓存的图片 URL（最多 6 并发）
    pub fn prefetch_urls<'a, I>(&self, urls: I, spec: ImageFitSpec) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        if !self.protocol.is_graphical() {
            return false;
        }

        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for raw in urls {
            let Some(url) = normalize_emote_url(raw) else {
                continue;
            };
            if !seen.insert(url.clone()) {
                continue;
            }
            if self.is_known_in_memory(&url, spec) {
                continue;
            }
            missing.push(url);
        }

        if missing.is_empty() {
            return false;
        }

        let any_loaded = AtomicBool::new(false);
        let worker_count = missing.len().min(MAX_IMAGE_PREFETCH_WORKERS);
        let next_idx = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..worker_count {
                s.spawn(|| {
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= missing.len() {
                            break;
                        }
                        if self.fetch_and_encode_one(&missing[idx], spec).is_some() {
                            any_loaded.store(true, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        any_loaded.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn seed_raw_image(&self, url: &str, spec: ImageFitSpec, raw_bytes: &[u8]) {
        if let Some(norm) = normalize_emote_url(url)
            && let Some(raw_path) = self.raw_cache_path(&url_sha256_hex(&norm), spec)
        {
            let _ = write_atomic(&raw_path, raw_bytes);
        }
    }
}

/// 通用终端多行图片渲染器（复用全局 `--emote`、TTY 与 `--json` 隔离策略）
#[derive(Clone)]
pub struct TerminalImageRenderer {
    store: Arc<ImageStore>,
}

impl TerminalImageRenderer {
    pub fn from_runtime() -> Self {
        let env = TerminalEnv::from_env();
        let protocol = resolve_effective_protocol(
            crate::cli::output::emote_mode(),
            crate::cli::output::is_json(),
            crate::cli::output::is_quiet(),
            crate::cli::output::is_no_color(),
            std::io::stdout().is_terminal(),
            &env,
        );
        if !protocol.is_graphical() {
            return Self::disabled(protocol);
        }
        // Sixel/Kitty/iTerm2 均探测真实单元格像素比例，保证多行缩放零变形
        let cell = CellPixelSize::detect();
        let cache_dir = crate::utils::paths::image_cache_dir().ok();
        Self {
            store: Arc::new(ImageStore::new(cache_dir, protocol, cell, true)),
        }
    }

    pub fn disabled(protocol: EmoteProtocol) -> Self {
        let safe_proto = if protocol.is_graphical() {
            EmoteProtocol::Plain
        } else {
            protocol
        };
        Self {
            store: Arc::new(ImageStore::new(
                None,
                safe_proto,
                CellPixelSize::default(),
                false,
            )),
        }
    }

    #[cfg(test)]
    pub fn with_store(store: Arc<ImageStore>) -> Self {
        Self { store }
    }

    pub fn store_handle(&self) -> Arc<ImageStore> {
        Arc::clone(&self.store)
    }

    pub fn is_graphical(&self) -> bool {
        self.store.protocol().is_graphical()
    }

    pub fn refresh_cell_size(&self) -> bool {
        if !self.is_graphical() {
            return false;
        }
        self.store.refresh_cell_size(CellPixelSize::detect())
    }

    pub fn prefetch_thumbnails<'a, I>(&self, urls: I, spec: ImageFitSpec)
    where
        I: IntoIterator<Item = &'a str>,
    {
        if self.is_graphical() {
            let _ = self.store.prefetch_urls(urls, spec);
        }
    }

    pub fn get_cached(&self, raw_url: &str, spec: ImageFitSpec) -> Option<RenderedBlockImage> {
        self.store.get_cached(raw_url, spec)
    }

    pub fn get_memory(&self, raw_url: &str, spec: ImageFitSpec) -> Option<RenderedBlockImage> {
        self.store.get_memory(raw_url, spec)
    }

    pub fn is_known_in_memory(&self, raw_url: &str, spec: ImageFitSpec) -> bool {
        self.store.is_known_in_memory(raw_url, spec)
    }
}

/// 根据当前终端尺寸计算评论缩略图的推荐最大行列规格（严格避免超过终端可视高度）
pub fn comment_thumbnail_spec(available_width: usize) -> ImageFitSpec {
    let term_rows = crossterm::terminal::size()
        .map(|(_, r)| r as usize)
        .unwrap_or(24);
    let max_cols = available_width.clamp(12, 42);
    let max_rows = term_rows.saturating_sub(4).clamp(4, 10);
    ImageFitSpec::comment_thumbnail(max_cols, max_rows)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    pub(crate) fn make_test_jpeg(w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let b = (((x + y) * 200) / (w + h).max(1)) as u8;
                img.put_pixel(x, y, Rgba([r, g, b, 255]));
            }
        }
        let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(rgb)
            .write_to(&mut cursor, ImageFormat::Jpeg)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn fit_image_cells_preserves_aspect_ratio_for_square_ultrawide_portrait_and_small() {
        let cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };

        // 接近正方形 633x657 放入 40x10 (400x200 px) -> 193x200 px -> 20x10 单元格
        let (c1, r1, pw1, ph1) = fit_image_cells(633, 657, 40, 10, cell, false);
        assert_eq!((c1, r1), (20, 10));
        assert!(pw1 <= 200 && ph1 == 200);

        // 超宽截图 1168x206 放入 40x10 (400x200 px) -> 400x71 px -> 40x4 单元格（不浪费多余空行）
        let (c2, r2, pw2, ph2) = fit_image_cells(1168, 206, 40, 10, cell, false);
        assert_eq!((c2, r2), (40, 4));
        assert_eq!(pw2, 400);
        assert!(ph2 <= 80);

        // 小图 80x80 在不放大模式下保持原尺寸 8x4，不被强行拉糊
        let (c3, r3, pw3, ph3) = fit_image_cells(80, 80, 40, 10, cell, false);
        assert_eq!((c3, r3, pw3, ph3), (8, 4, 80, 80));

        // 弹窗允许适度放大（最多 2 倍）
        let (c4, r4, pw4, ph4) = fit_image_cells(80, 80, 40, 10, cell, true);
        assert_eq!((c4, r4, pw4, ph4), (16, 8, 160, 160));
    }

    #[test]
    fn hdslb_thumbnail_url_chooses_jpg_or_png_and_skips_existing_params() {
        assert_eq!(
            hdslb_thumbnail_url("https://i0.hdslb.com/bfs/new_dyn/abc.jpg", 480).as_deref(),
            Some("https://i0.hdslb.com/bfs/new_dyn/abc.jpg@480w.jpg")
        );
        assert_eq!(
            hdslb_thumbnail_url("https://i1.hdslb.com/bfs/new_dyn/abc.webp", 1080).as_deref(),
            Some("https://i1.hdslb.com/bfs/new_dyn/abc.webp@1080w.jpg")
        );
        assert_eq!(
            hdslb_thumbnail_url("https://i0.hdslb.com/bfs/new_dyn/alpha.png", 480).as_deref(),
            Some("https://i0.hdslb.com/bfs/new_dyn/alpha.png@480w.png")
        );
        assert_eq!(
            hdslb_thumbnail_url("https://i0.hdslb.com/bfs/new_dyn/abc.jpg@200w.webp", 480),
            None
        );
        assert_eq!(
            hdslb_thumbnail_url("https://example.com/bfs/abc.jpg", 480),
            None
        );
    }

    #[test]
    fn encode_block_image_decodes_jpeg_across_sixel_kitty_and_iterm2() {
        let jpeg = make_test_jpeg(320, 160);
        let cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };
        let spec = ImageFitSpec::comment_thumbnail(24, 8);

        let sixel = encode_block_image(&jpeg, EmoteProtocol::Sixel, spec, cell).unwrap();
        assert!(sixel.is_sixel);
        assert_eq!((sixel.cols, sixel.rows), (24, 6));
        assert!(sixel.seq.starts_with("\x1bP0;1;0q\"1;1;240;120"));
        assert!(sixel.seq.ends_with("\x1b\\"));

        let kitty = encode_block_image(&jpeg, EmoteProtocol::Kitty, spec, cell).unwrap();
        assert!(!kitty.is_sixel);
        assert_eq!((kitty.cols, kitty.rows), (24, 6));
        assert!(kitty.seq.starts_with("\x1b_Ga=T,f=100,c=24,r=6,C=1,q=2,m="));
        assert!(kitty.seq.ends_with("\x1b\\"));

        let iterm = encode_block_image(&jpeg, EmoteProtocol::ITerm2, spec, cell).unwrap();
        assert!(!iterm.is_sixel);
        assert_eq!((iterm.cols, iterm.rows), (24, 6));
        assert!(iterm.seq.starts_with("\x1b]1337;File=inline=1;width=24;height=6;preserveAspectRatio=1:"));
        assert!(iterm.seq.ends_with('\x07'));

        // Text / Plain 模式严禁生成任何图形序列
        assert!(encode_block_image(&jpeg, EmoteProtocol::Text, spec, cell).is_none());
        assert!(encode_block_image(&jpeg, EmoteProtocol::Plain, spec, cell).is_none());
    }

    #[test]
    fn scrolling_image_strips_reserve_rows_wrap_horizontally_and_never_emit_zero_cuf() {
        let img_a = RenderedBlockImage {
            seq: "IMG_A".to_string(),
            cols: 18,
            rows: 4,
            src_w: 180,
            src_h: 80,
            is_sixel: true,
        };
        let img_b = RenderedBlockImage {
            seq: "IMG_B".to_string(),
            cols: 18,
            rows: 6,
            src_w: 180,
            src_h: 120,
            is_sixel: true,
        };
        let img_c = RenderedBlockImage {
            seq: "IMG_C".to_string(),
            cols: 18,
            rows: 3,
            src_w: 180,
            src_h: 60,
            is_sixel: true,
        };

        // 宽 40：A(18) + gap(2) + B(18) = 38 <= 40 排第 1 条带（高 max(4,6)=6）；C 换到第 2 条带（高 3）
        let out = format_scrolling_image_strips(&[img_a.clone(), img_b, img_c], "      │ ", 8, 40);
        assert!(out.contains("      │ \n"));
        assert!(out.contains("\r\x1b[6A\x1b[8C\x1b[sIMG_A\x1b[u\x1b[20C\x1b[sIMG_B\x1b[u\r\x1b[6B"));
        assert!(out.contains("\r\x1b[3A\x1b[8C\x1b[sIMG_C\x1b[u\r\x1b[3B"));

        // indent_width == 0 时绝不能输出 \x1b[0C（VT100 会误移动 1 列）
        let no_indent = format_scrolling_image_strips(&[img_a], "", 0, 40);
        assert!(!no_indent.contains("\x1b[0C"));
        assert!(no_indent.contains("\r\x1b[4A\x1b[sIMG_A\x1b[u\r\x1b[4B"));
    }

    #[test]
    fn image_store_caches_on_disk_and_rejects_corrupt_http_200_payloads() {
        let jpeg = make_test_jpeg(200, 100);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if first.starts_with("GET /ok.jpg ") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        jpeg.len()
                    )
                    .unwrap();
                    stream.write_all(&jpeg).unwrap();
                } else {
                    let html = b"<html>error</html>";
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        html.len()
                    )
                    .unwrap();
                    stream.write_all(html).unwrap();
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };
        let spec = ImageFitSpec::comment_thumbnail(30, 8);
        let store = ImageStore::new(Some(dir.path().to_path_buf()), EmoteProtocol::Sixel, cell, true);

        let ok_url = format!("{base}/ok.jpg");
        let bad_url = format!("{base}/bad.jpg");
        assert!(store.prefetch_urls([ok_url.as_str(), bad_url.as_str()], spec));

        let hit = store.get_memory(&ok_url, spec).expect("valid jpeg should be cached");
        assert_eq!((hit.src_w, hit.src_h), (200, 100));
        assert!(store.get_memory(&bad_url, spec).is_none());

        // 损坏的 HTTP 200 HTML 绝不能落盘到 raw/ 缓存
        let bad_raw = dir
            .path()
            .join("raw")
            .join(format!("thumb_{}.img", url_sha256_hex(&bad_url)));
        assert!(!bad_raw.exists());

        srv.join().unwrap();

        // 断网新实例应直接命中磁盘编码缓存
        let offline = ImageStore::new(Some(dir.path().to_path_buf()), EmoteProtocol::Sixel, cell, false);
        let cached = offline.get_cached(&ok_url, spec).expect("disk cache should hit");
        assert_eq!(cached, hit);
    }
}
