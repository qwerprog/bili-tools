use super::EmoteProtocol;
use super::encode::{
    CellPixelSize, encode_iterm2_inline, encode_kitty_inline, encode_sixel_inline,
};
use crate::api::client::DEFAULT_USER_AGENT;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const EMOTE_HTTP_TIMEOUT_SECS: u64 = 5;
const MAX_EMOTE_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PREFETCH_WORKERS: usize = 8;
const MAX_CELL_RESIZE_RETRIES: usize = 3;
const INDEX_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;
const INDEX_CACHE_FILENAME: &str = "index_pkg1.json";

#[derive(Debug, PartialEq, Eq)]
enum DiskCacheResult {
    /// 已将当前尺寸的序列（或明确解码失败 `None`）提交至 `encoded_mem`
    Committed(Option<String>),
    /// 磁盘无编码缓存也无原图缓存
    Miss,
    /// 读取/转码期间发生并发 `refresh_cell_size`，结果未写入 `encoded_mem`，需按新尺寸重试
    StaleCell,
}

#[derive(Debug, PartialEq, Eq)]
enum CacheLookup {
    /// 命中内存或磁盘并已提交当前尺寸的 `encoded_mem`（含已知失败 `None`）
    Hit(Option<String>),
    /// 内存与磁盘均未命中（需走网络下载）
    Miss,
    /// 磁盘已有原图/编码缓存，但连续并发缩放导致本次未能提交当前尺寸，不应重复触发网络下载
    StaleCell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedEmoteIndex {
    fetched_at: u64,
    emotes: HashMap<String, String>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 归一化表情图片 URL（补全协议相对 URL、仅对 B 站 CDN 升级 HTTPS、拒绝非 HTTP(S) 协议）
pub fn normalize_emote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        // 仅对 B 站静态图床升级 HTTPS，保留本地 127.0.0.1 / localhost 测试服务地址
        if rest.starts_with("i0.hdslb.com/")
            || rest.starts_with("i1.hdslb.com/")
            || rest.starts_with("i2.hdslb.com/")
            || rest.starts_with("s1.hdslb.com/")
        {
            format!("https://{rest}")
        } else {
            trimmed.to_string()
        }
    } else if trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        return None;
    };
    Some(url)
}

/// 计算 URL 的 SHA-256 十六进制哈希，用作安全的缓存文件名（杜绝路径穿越与非法字符）
pub fn url_sha256_hex(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cache path missing parent",
        ));
    };
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    let _ = tmp.persist(path);
    Ok(())
}

/// 免登录拉取 B 站「小黄脸」表情包索引：`GET /x/emote/package?business=reply&ids=1`
/// 仅带常规 `User-Agent`，不发送登录 Cookie。
pub fn fetch_anonymous_small_yellow_face_index() -> Option<HashMap<String, String>> {
    let url = format!(
        "{}/x/emote/package?business=reply&ids=1",
        crate::api::client::api_base_url()
    );
    let resp = minreq::get(&url)
        .with_timeout(EMOTE_HTTP_TIMEOUT_SECS)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .send()
        .ok()?;
    if !(200..300).contains(&resp.status_code) {
        return None;
    }
    let text = resp.as_str().ok()?;
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    parse_emote_package_response(&json)
}

pub(crate) fn parse_emote_package_response(
    json: &serde_json::Value,
) -> Option<HashMap<String, String>> {
    if json["code"].as_i64() != Some(0) {
        return None;
    }
    let packages = json["data"]["packages"].as_array()?;
    let mut map = HashMap::new();
    for pkg in packages {
        if let Some(emotes) = pkg["emote"].as_array() {
            for item in emotes {
                let Some(text) = item["text"].as_str().map(str::trim) else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                if let Some(url) = item["url"].as_str().and_then(normalize_emote_url) {
                    map.entry(text.to_string()).or_insert(url);
                }
            }
        }
    }
    if map.is_empty() { None } else { Some(map) }
}

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// 若为 B 站 BFS 图床的非 PNG 地址（如动图 `.gif`/`.webp`/`.jpg` 且不含 `@` 或 `?`），
/// 构造静态 PNG 转码兜底地址（`{url}@.png`），无需引入额外图片解码依赖即可兼容非 PNG 表情。
pub(crate) fn hdslb_png_fallback_url(url: &str) -> Option<String> {
    if url.contains('@') || url.contains('?') {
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
    if path.to_ascii_lowercase().ends_with(".png") {
        return None;
    }
    Some(format!("{url}@.png"))
}

fn fetch_raw_image_bytes(url: &str) -> Option<Vec<u8>> {
    let resp = minreq::get(url)
        .with_timeout(EMOTE_HTTP_TIMEOUT_SECS)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Referer", "https://www.bilibili.com/")
        .send()
        .ok()?;
    if !(200..300).contains(&resp.status_code) {
        return None;
    }
    let bytes = resp.into_bytes();
    if bytes.is_empty() || bytes.len() > MAX_EMOTE_IMAGE_BYTES {
        return None;
    }
    Some(bytes)
}

fn download_image_bytes(url: &str) -> Option<Vec<u8>> {
    let bytes = fetch_raw_image_bytes(url)?;
    if !bytes.starts_with(PNG_MAGIC)
        && let Some(png_url) = hdslb_png_fallback_url(url)
        && let Some(converted) = fetch_raw_image_bytes(&png_url)
        && converted.starts_with(PNG_MAGIC)
    {
        return Some(converted);
    }
    Some(bytes)
}

enum FallbackIndexState {
    /// 尚未尝试读盘或拉取
    Unloaded,
    /// 已尝试读盘且未命中，尚未尝试网络拉取
    DiskMissing,
    /// 命中已过期的磁盘缓存（可供非阻塞渲染临时展示，但下次 `allow_fetch=true` 仍会刷新）
    Stale(HashMap<String, String>),
    /// 已加载新鲜缓存或本进程已完成一次网络刷新
    Loaded(HashMap<String, String>),
}

/// 线程安全的表情原图与编码序列双层缓存（内存 + 磁盘 `~/.cache/bit/emotes/`）
pub struct EmoteStore {
    cache_dir: Option<PathBuf>,
    protocol: EmoteProtocol,
    cell: RwLock<CellPixelSize>,
    allow_network: bool,
    encoded_mem: RwLock<HashMap<String, Option<String>>>,
    fallback_index: RwLock<FallbackIndexState>,
    fallback_fetch_lock: Mutex<()>,
}

impl EmoteStore {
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
            encoded_mem: RwLock::new(HashMap::new()),
            fallback_index: RwLock::new(FallbackIndexState::Unloaded),
            fallback_fetch_lock: Mutex::new(()),
        }
    }

    pub fn protocol(&self) -> EmoteProtocol {
        self.protocol
    }

    pub fn cell_size(&self) -> CellPixelSize {
        *self.cell.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 终端窗口/字号缩放时更新 Sixel 单元格像素尺寸；若尺寸发生变化则原子清空内存编码缓存并返回 `true`
    pub fn refresh_cell_size(&self, new_cell: CellPixelSize) -> bool {
        if self.protocol != EmoteProtocol::Sixel {
            return false;
        }
        let mut cell_guard = self.cell.write().unwrap_or_else(|e| e.into_inner());
        if *cell_guard == new_cell {
            return false;
        }
        *cell_guard = new_cell;
        // 保持 cell 写锁覆盖 encoded_mem.clear()，与 insert_encoded_mem_if_cell_matches 的
        // cell 读锁 -> encoded_mem 写锁顺序配合，杜绝并发写入旧尺寸序列污染新缓存
        self.encoded_mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        true
    }

    fn proto_cache_subdir(&self, cell: CellPixelSize) -> Option<String> {
        match self.protocol {
            EmoteProtocol::Sixel => Some(format!("sixel_v2_{}x{}", cell.cell_w, cell.cell_h)),
            EmoteProtocol::Kitty => Some("kitty_v1".to_string()),
            EmoteProtocol::ITerm2 => Some("iterm2_v1".to_string()),
            EmoteProtocol::Text | EmoteProtocol::Plain => None,
        }
    }

    fn raw_cache_path(&self, url_hash: &str) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|root| root.join("raw").join(format!("{url_hash}.png")))
    }

    fn encoded_cache_path(&self, url_hash: &str, cell: CellPixelSize) -> Option<PathBuf> {
        let subdir = self.proto_cache_subdir(cell)?;
        self.cache_dir
            .as_ref()
            .map(|root| root.join("encoded").join(subdir).join(format!("{url_hash}.seq")))
    }

    fn index_cache_path(&self) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|root| root.join(INDEX_CACHE_FILENAME))
    }

    fn encode_for_protocol(&self, png_bytes: &[u8], cell: CellPixelSize) -> Option<String> {
        match self.protocol {
            EmoteProtocol::Sixel => encode_sixel_inline(png_bytes, cell),
            EmoteProtocol::Kitty => encode_kitty_inline(png_bytes),
            EmoteProtocol::ITerm2 => encode_iterm2_inline(png_bytes),
            EmoteProtocol::Text | EmoteProtocol::Plain => None,
        }
    }

    /// 仅在当前单元格尺寸仍与编码时快照的 `expected_cell` 一致时写入内存缓存，
    /// 避免后台线程并发缩放期间把旧尺寸序列写回新尺寸的 `encoded_mem`。
    fn insert_encoded_mem_if_cell_matches(
        &self,
        url: String,
        value: Option<String>,
        expected_cell: CellPixelSize,
    ) -> bool {
        let cell_guard = self.cell.read().unwrap_or_else(|e| e.into_inner());
        if self.protocol == EmoteProtocol::Sixel && *cell_guard != expected_cell {
            return false;
        }
        self.encoded_mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url, value);
        true
    }

    fn encode_and_cache_raw(
        &self,
        url: String,
        url_hash: &str,
        raw_bytes: &[u8],
        cell: CellPixelSize,
    ) -> (Option<String>, bool) {
        let encoded = self.encode_for_protocol(raw_bytes, cell);
        if let Some(ref seq) = encoded
            && let Some(enc_path) = self.encoded_cache_path(url_hash, cell)
        {
            let _ = write_atomic(&enc_path, seq.as_bytes());
        }
        let committed = self.insert_encoded_mem_if_cell_matches(url, encoded.clone(), cell);
        (encoded, committed)
    }

    fn load_or_transcode_from_disk(&self, url: &str, cell: CellPixelSize) -> DiskCacheResult {
        let hash = url_sha256_hex(url);

        // 1. 优先命中已按当前协议与单元格尺寸编码好的磁盘序列缓存
        if let Some(enc_path) = self.encoded_cache_path(&hash, cell)
            && let Ok(seq) = fs::read_to_string(&enc_path)
            && !seq.is_empty()
        {
            return if self.insert_encoded_mem_if_cell_matches(
                url.to_string(),
                Some(seq.clone()),
                cell,
            ) {
                DiskCacheResult::Committed(Some(seq))
            } else {
                DiskCacheResult::StaleCell
            };
        }

        // 2. 若命中原图缓存，进程内纯代码转码并回写同一快照尺寸的编码缓存
        if let Some(raw_path) = self.raw_cache_path(&hash)
            && let Ok(raw_bytes) = fs::read(&raw_path)
            && !raw_bytes.is_empty()
        {
            let (encoded, committed) =
                self.encode_and_cache_raw(url.to_string(), &hash, &raw_bytes, cell);
            return if committed {
                DiskCacheResult::Committed(encoded)
            } else {
                DiskCacheResult::StaleCell
            };
        }

        DiskCacheResult::Miss
    }

    fn lookup_cached_sequence(&self, url: &str) -> CacheLookup {
        for _ in 0..MAX_CELL_RESIZE_RETRIES {
            if let Some(entry) = self
                .encoded_mem
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(url)
            {
                return CacheLookup::Hit(entry.clone());
            }

            let cell = self.cell_size();
            match self.load_or_transcode_from_disk(url, cell) {
                DiskCacheResult::Committed(seq) => return CacheLookup::Hit(seq),
                DiskCacheResult::Miss => return CacheLookup::Miss,
                DiskCacheResult::StaleCell => continue,
            }
        }
        CacheLookup::StaleCell
    }

    /// 纯内存查询（零磁盘 I/O、零转码、零哈希；专供 TUI 主线程渲染热路径使用）
    pub fn get_memory_sequence(&self, raw_url: &str) -> Option<String> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        self.encoded_mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&url)
            .and_then(Clone::clone)
    }

    /// 仅查内存与本地磁盘缓存（不发起网络请求；命中原图缓存时进程内转码并回写编码缓存）
    pub fn get_cached_sequence(&self, raw_url: &str) -> Option<String> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        match self.lookup_cached_sequence(&url) {
            CacheLookup::Hit(seq) => seq,
            CacheLookup::Miss | CacheLookup::StaleCell => None,
        }
    }

    /// 检查该 URL 是否已在内存缓存（成功或已记录失败，避免 TUI 重复派发后台下载）
    pub fn is_known_in_memory(&self, raw_url: &str) -> bool {
        let Some(url) = normalize_emote_url(raw_url) else {
            return true;
        };
        self.encoded_mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&url)
    }

    /// 拉取单个 URL（命中缓存直接返回，否则下载原图并编码落盘）
    pub fn fetch_and_encode_one(&self, raw_url: &str) -> Option<String> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;
        match self.lookup_cached_sequence(&url) {
            CacheLookup::Hit(seq) => return seq,
            CacheLookup::StaleCell => return None,
            CacheLookup::Miss => {}
        }

        let cell = self.cell_size();
        if !self.allow_network {
            self.insert_encoded_mem_if_cell_matches(url, None, cell);
            return None;
        }

        let hash = url_sha256_hex(&url);
        let raw_bytes = match download_image_bytes(&url) {
            Some(b) => b,
            None => {
                self.insert_encoded_mem_if_cell_matches(url, None, cell);
                return None;
            }
        };

        let mut persisted_raw = false;
        for _ in 0..MAX_CELL_RESIZE_RETRIES {
            // 网络下载可能耗时，每次编码前重新快照当前单元格尺寸，确保编码结果与磁盘/内存键严格一致；
            // 仅在确认图像可解码后再落盘 raw PNG，防止异常 HTTP 200 HTML/损坏响应永久污染磁盘缓存。
            let encode_cell = self.cell_size();
            let (encoded, committed) =
                self.encode_and_cache_raw(url.clone(), &hash, &raw_bytes, encode_cell);
            if encoded.is_some()
                && !persisted_raw
                && let Some(raw_path) = self.raw_cache_path(&hash)
            {
                let _ = write_atomic(&raw_path, &raw_bytes);
                persisted_raw = true;
            }
            if committed {
                return encoded;
            }
        }
        None
    }

    /// 并发预取一批未进入内存缓存的表情 URL（磁盘读取/转码与网络下载均并行，最多 8 并发）。
    /// 返回是否至少有 1 个表情成功变为可用图形序列。
    pub fn prefetch_urls<'a, I>(&self, urls: I) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        if !self.protocol.is_graphical() {
            return false;
        }

        let mut seen = HashSet::new();
        let mut missing: Vec<String> = Vec::new();
        for raw in urls {
            let Some(url) = normalize_emote_url(raw) else {
                continue;
            };
            if !seen.insert(url.clone()) {
                continue;
            }
            if self.is_known_in_memory(&url) {
                continue;
            }
            missing.push(url);
        }

        if missing.is_empty() {
            return false;
        }

        let any_loaded = AtomicBool::new(false);
        let worker_count = missing.len().min(MAX_PREFETCH_WORKERS);
        let next_idx = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..worker_count {
                s.spawn(|| {
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= missing.len() {
                            break;
                        }
                        if self.fetch_and_encode_one(&missing[idx]).is_some() {
                            any_loaded.store(true, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        any_loaded.load(Ordering::Relaxed)
    }

    /// 免登录「小黄脸」兜底索引是否已加载完毕（命中新鲜磁盘缓存或已完成网络刷新）
    pub fn is_fallback_loaded(&self) -> bool {
        matches!(
            *self
                .fallback_index
                .read()
                .unwrap_or_else(|e| e.into_inner()),
            FallbackIndexState::Loaded(_)
        )
    }

    /// 纯内存查询免登录「小黄脸」兜底索引（零磁盘 I/O，专供 TUI 主线程渲染热路径）
    pub fn lookup_fallback_memory_only(&self, token: &str) -> Option<String> {
        let guard = self
            .fallback_index
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match &*guard {
            FallbackIndexState::Loaded(map) | FallbackIndexState::Stale(map) => {
                map.get(token).cloned()
            }
            FallbackIndexState::Unloaded | FallbackIndexState::DiskMissing => None,
        }
    }

    /// 查询免登录「小黄脸」兜底索引（`allow_fetch` 控制未命中新鲜磁盘缓存时是否发起网络拉取）
    pub fn lookup_fallback_url(&self, token: &str, allow_fetch: bool) -> Option<String> {
        let need_disk_probe = {
            let guard = self
                .fallback_index
                .read()
                .unwrap_or_else(|e| e.into_inner());
            match &*guard {
                FallbackIndexState::Loaded(map) => return map.get(token).cloned(),
                FallbackIndexState::Stale(map) if !allow_fetch || !self.allow_network => {
                    return map.get(token).cloned();
                }
                FallbackIndexState::DiskMissing if !allow_fetch || !self.allow_network => {
                    return None;
                }
                FallbackIndexState::Unloaded => true,
                FallbackIndexState::DiskMissing | FallbackIndexState::Stale(_) => false,
            }
        };

        // 首次访问时仅探测一次磁盘缓存；过期缓存标记为 Stale 而非 Loaded，确保后续 allow_fetch=true 可正常刷新
        if need_disk_probe {
            let disk_state = if let Some(path) = self.index_cache_path()
                && let Ok(content) = fs::read_to_string(&path)
                && let Ok(cached) = serde_json::from_str::<CachedEmoteIndex>(&content)
                && !cached.emotes.is_empty()
            {
                let age = now_unix_secs().saturating_sub(cached.fetched_at);
                if age < INDEX_CACHE_TTL_SECS {
                    FallbackIndexState::Loaded(cached.emotes)
                } else {
                    FallbackIndexState::Stale(cached.emotes)
                }
            } else {
                FallbackIndexState::DiskMissing
            };

            let mut guard = self
                .fallback_index
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, FallbackIndexState::Unloaded) {
                *guard = disk_state;
            }
            match &*guard {
                FallbackIndexState::Loaded(map) => return map.get(token).cloned(),
                FallbackIndexState::Stale(map) if !allow_fetch || !self.allow_network => {
                    return map.get(token).cloned();
                }
                FallbackIndexState::DiskMissing if !allow_fetch || !self.allow_network => {
                    return None;
                }
                _ => {}
            }
        }

        if !allow_fetch || !self.allow_network {
            return self.lookup_fallback_memory_only(token);
        }

        // 串行化网络刷新，避免多线程重复请求 `/x/emote/package?business=reply&ids=1`
        let _fetch_guard = self
            .fallback_fetch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let guard = self
                .fallback_index
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let FallbackIndexState::Loaded(map) = &*guard {
                return map.get(token).cloned();
            }
        }

        let fetched = fetch_anonymous_small_yellow_face_index();
        let mut guard = self
            .fallback_index
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let resolved_map = match fetched {
            Some(map) => {
                if let Some(path) = self.index_cache_path() {
                    let payload = CachedEmoteIndex {
                        fetched_at: now_unix_secs(),
                        emotes: map.clone(),
                    };
                    if let Ok(bytes) = serde_json::to_vec(&payload) {
                        let _ = write_atomic(&path, &bytes);
                    }
                }
                map
            }
            None => match std::mem::replace(&mut *guard, FallbackIndexState::Unloaded) {
                FallbackIndexState::Stale(stale) | FallbackIndexState::Loaded(stale) => stale,
                FallbackIndexState::Unloaded | FallbackIndexState::DiskMissing => HashMap::new(),
            },
        };

        let res = resolved_map.get(token).cloned();
        *guard = FallbackIndexState::Loaded(resolved_map);
        res
    }

    /// 预热免登录小黄脸索引（适合后台线程或批量预取阶段提前加载，避免渲染阶段阻塞）
    pub fn ensure_fallback_index_loaded(&self) -> bool {
        let was_loaded = self.is_fallback_loaded();
        let _ = self.lookup_fallback_url("[doge]", true);
        !was_loaded
    }

    #[cfg(test)]
    pub(crate) fn seed_fallback_index(&self, map: HashMap<String, String>) {
        let mut guard = self
            .fallback_index
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = FallbackIndexState::Loaded(map);
    }

    #[cfg(test)]
    pub(crate) fn seed_raw_png(&self, url: &str, png_bytes: &[u8]) {
        if let Some(norm) = normalize_emote_url(url)
            && let Some(raw_path) = self.raw_cache_path(&url_sha256_hex(&norm))
        {
            let _ = write_atomic(&raw_path, png_bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::emote::encode::tests::make_test_png;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn normalize_url_upgrades_hdslb_and_rejects_unsafe_schemes() {
        assert_eq!(
            normalize_emote_url("http://i0.hdslb.com/bfs/emote/a.png").as_deref(),
            Some("https://i0.hdslb.com/bfs/emote/a.png")
        );
        assert_eq!(
            normalize_emote_url("//i0.hdslb.com/bfs/emote/b.png").as_deref(),
            Some("https://i0.hdslb.com/bfs/emote/b.png")
        );
        assert_eq!(
            normalize_emote_url("http://127.0.0.1:8080/doge.png").as_deref(),
            Some("http://127.0.0.1:8080/doge.png")
        );
        assert_eq!(normalize_emote_url(""), None);
        assert_eq!(normalize_emote_url("file:///etc/passwd"), None);
        assert_eq!(normalize_emote_url("javascript:alert(1)"), None);
    }

    #[test]
    fn disk_cache_reuses_encoded_and_raw_across_instances() {
        let dir = tempfile::tempdir().unwrap();
        let png = make_test_png(32, 32);
        let url = "https://example.com/emotes/doge.png";

        let store1 = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        );
        store1.seed_raw_png(url, &png);

        // 首次从 raw PNG 转码并写入 encoded 缓存
        let seq1 = store1.get_cached_sequence(url).expect("should encode from raw");
        assert!(seq1.starts_with("\x1b[s\x1bP0;1;0q\"1;1;20;20"));

        // 删除 raw PNG 后，新实例仍应直接命中 encoded/{proto_cell}/{hash}.seq
        let hash = url_sha256_hex(url);
        fs::remove_file(dir.path().join("raw").join(format!("{hash}.png"))).unwrap();

        let store2 = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        );
        let seq2 = store2
            .get_cached_sequence(url)
            .expect("should hit encoded disk cache");
        assert_eq!(seq1, seq2);

        // 换一个不同单元格尺寸时，缓存键隔离，不会错误复用旧尺寸序列
        let store3 = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 14,
                cell_h: 28,
            },
            false,
        );
        assert!(store3.get_cached_sequence(url).is_none());
    }

    #[test]
    fn concurrent_prefetch_and_anonymous_package_index_work_over_mock_http() {
        let _env_lock = crate::api::client::TEST_ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct RestoreApi(Option<String>);
        impl Drop for RestoreApi {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("BT_API_BASE_URL", v),
                        None => std::env::remove_var("BT_API_BASE_URL"),
                    }
                }
            }
        }
        let _restore = RestoreApi(std::env::var("BT_API_BASE_URL").ok());

        let png_a = make_test_png(32, 32);
        let png_b = make_test_png(48, 48);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_srv = base.clone();
        let hit_count = Arc::new(AtomicUsize::new(0));
        let hits_srv = hit_count.clone();

        let handle = std::thread::spawn(move || {
            // 预期 3 次请求：1 次 package 索引 + 2 次 PNG 图片
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut saw_ua = false;
                let mut saw_cookie = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("user-agent:") {
                        saw_ua = true;
                    }
                    if lower.starts_with("cookie:") {
                        saw_cookie = true;
                    }
                }
                assert!(saw_ua, "emote request must send User-Agent");
                assert!(!saw_cookie, "anonymous emote endpoint must not require Cookie");

                if first.starts_with("GET /x/emote/package?business=reply&ids=1 ") {
                    let body = serde_json::json!({
                        "code": 0,
                        "data": {
                            "packages": [{
                                "id": 1,
                                "text": "小黄脸",
                                "emote": [
                                    { "text": "[doge]", "url": format!("{base_for_srv}/img/doge.png") },
                                    { "text": "[笑哭]", "url": format!("{base_for_srv}/img/xiaoku.png") }
                                ]
                            }]
                        }
                    })
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                } else if first.starts_with("GET /img/doge.png ") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_a.len()
                    )
                    .unwrap();
                    stream.write_all(&png_a).unwrap();
                } else if first.starts_with("GET /img/xiaoku.png ") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_b.len()
                    )
                    .unwrap();
                    stream.write_all(&png_b).unwrap();
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                }
            }
        });

        unsafe { std::env::set_var("BT_API_BASE_URL", &base) };

        let dir = tempfile::tempdir().unwrap();
        let store = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Kitty,
            CellPixelSize::default(),
            true,
        );

        let doge_url = store
            .lookup_fallback_url("[doge]", true)
            .expect("should fetch [doge] from pkg1");
        let xiaoku_url = store
            .lookup_fallback_url("[笑哭]", true)
            .expect("should hit cached pkg1 for [笑哭]");
        assert_eq!(doge_url, format!("{base}/img/doge.png"));
        assert_eq!(xiaoku_url, format!("{base}/img/xiaoku.png"));

        // 并发预取（含重复 URL 去重）
        store.prefetch_urls([doge_url.as_str(), xiaoku_url.as_str(), doge_url.as_str()]);

        let seq_a = store
            .get_cached_sequence(&doge_url)
            .expect("doge should be cached");
        let seq_b = store
            .get_cached_sequence(&xiaoku_url)
            .expect("xiaoku should be cached");
        assert!(seq_a.starts_with("\x1b_Ga=T,f=100,c=2,r=1,q=2,m="));
        assert!(seq_a.contains("m=0;") && seq_a.ends_with("\x1b\\"));
        assert!(seq_b.starts_with("\x1b_Ga=T,f=100,c=2,r=1,q=2,m="));
        assert!(seq_b.contains("m=0;") && seq_b.ends_with("\x1b\\"));

        handle.join().unwrap();
        assert_eq!(hit_count.load(Ordering::SeqCst), 3);

        // 再次构造新实例且断网：索引与编码均应直接命中磁盘缓存
        let offline = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Kitty,
            CellPixelSize::default(),
            false,
        );
        assert_eq!(
            offline.lookup_fallback_url("[doge]", false).as_deref(),
            Some(doge_url.as_str())
        );
        assert_eq!(offline.get_cached_sequence(&doge_url), Some(seq_a));
    }

    #[test]
    fn stale_fallback_index_read_without_fetch_does_not_block_subsequent_refresh() {
        let _env_lock = crate::api::client::TEST_ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct RestoreApi(Option<String>);
        impl Drop for RestoreApi {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("BT_API_BASE_URL", v),
                        None => std::env::remove_var("BT_API_BASE_URL"),
                    }
                }
            }
        }
        let _restore = RestoreApi(std::env::var("BT_API_BASE_URL").ok());

        let dir = tempfile::tempdir().unwrap();
        // 写入 10 天前的过期磁盘索引
        let stale_payload = CachedEmoteIndex {
            fetched_at: now_unix_secs().saturating_sub(10 * 24 * 3600),
            emotes: HashMap::from([(
                "[doge]".to_string(),
                "https://example.com/old_doge.png".to_string(),
            )]),
        };
        write_atomic(
            &dir.path().join(INDEX_CACHE_FILENAME),
            &serde_json::to_vec(&stale_payload).unwrap(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let base_srv = base.clone();
        let handle = std::thread::spawn(move || {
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
            assert!(first.starts_with("GET /x/emote/package?business=reply&ids=1 "));
            let body = serde_json::json!({
                "code": 0,
                "data": {
                    "packages": [{
                        "id": 1,
                        "emote": [
                            { "text": "[doge]", "url": format!("{base_srv}/new_doge.png") },
                            { "text": "[吃瓜]", "url": format!("{base_srv}/chigua.png") }
                        ]
                    }]
                }
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        unsafe { std::env::set_var("BT_API_BASE_URL", &base) };

        let store = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize::default(),
            true,
        );

        // 先用 allow_fetch=false 读取：可返回过期旧条目用于临时展示，但绝不能将状态锁死为 Loaded
        assert_eq!(
            store.lookup_fallback_url("[doge]", false).as_deref(),
            Some("https://example.com/old_doge.png")
        );
        assert!(!store.is_fallback_loaded());

        // 随后 allow_fetch=true（如后台刷新）必须正常向服务端拉取最新索引并覆盖磁盘缓存
        assert_eq!(
            store.lookup_fallback_url("[吃瓜]", true).as_deref(),
            Some(format!("{base}/chigua.png").as_str())
        );
        assert_eq!(
            store.lookup_fallback_url("[doge]", false).as_deref(),
            Some(format!("{base}/new_doge.png").as_str())
        );
        assert!(store.is_fallback_loaded());
        handle.join().unwrap();
    }

    #[test]
    fn hdslb_png_fallback_and_refresh_cell_size_work() {
        assert_eq!(
            hdslb_png_fallback_url("https://i0.hdslb.com/bfs/live/abc.gif").as_deref(),
            Some("https://i0.hdslb.com/bfs/live/abc.gif@.png")
        );
        assert_eq!(
            hdslb_png_fallback_url("https://i1.hdslb.com/bfs/garb/item/x.webp").as_deref(),
            Some("https://i1.hdslb.com/bfs/garb/item/x.webp@.png")
        );
        assert_eq!(
            hdslb_png_fallback_url("https://i0.hdslb.com/bfs/emote/a.png"),
            None
        );
        assert_eq!(
            hdslb_png_fallback_url("https://i0.hdslb.com/bfs/emote/a.gif@64w.webp"),
            None
        );
        assert_eq!(
            hdslb_png_fallback_url("https://example.com/bfs/a.gif"),
            None
        );

        let dir = tempfile::tempdir().unwrap();
        let url = "https://example.com/resize_doge.png";
        let store = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        );
        store.seed_raw_png(url, &make_test_png(48, 48));
        assert!(store.prefetch_urls([url]));
        let seq_20 = store.get_memory_sequence(url).unwrap();
        assert!(seq_20.contains("\"1;1;20;20"));

        // 模拟终端字号放大 -> 清空内存缓存并按新像素尺寸从 raw 重编
        assert!(!store.refresh_cell_size(CellPixelSize {
            cell_w: 10,
            cell_h: 20
        }));
        assert!(store.refresh_cell_size(CellPixelSize {
            cell_w: 14,
            cell_h: 28
        }));
        assert!(store.get_memory_sequence(url).is_none());
        assert!(store.prefetch_urls([url]));
        let seq_28 = store.get_memory_sequence(url).unwrap();
        assert!(seq_28.contains("\"1;1;28;28"));
    }

    #[test]
    fn stale_cell_snapshot_does_not_poison_new_disk_cache_or_memory_after_resize() {
        let dir = tempfile::tempdir().unwrap();
        let old_cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };
        let new_cell = CellPixelSize {
            cell_w: 14,
            cell_h: 28,
        };
        let png = make_test_png(48, 48);
        let url_a = "https://example.com/resize_race_a.png";
        let url_b = "https://example.com/resize_race_b.png";
        let hash_a = url_sha256_hex(url_a);
        let hash_b = url_sha256_hex(url_b);

        let store = EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            old_cell,
            false,
        );
        store.seed_raw_png(url_a, &png);
        store.seed_raw_png(url_b, &png);

        // 先生成 url_a 在旧尺寸下的磁盘编码缓存
        let seq_a_old = store
            .get_cached_sequence(url_a)
            .expect("old cell should encode url_a");
        assert!(seq_a_old.contains("\"1;1;20;20"));

        // 模拟终端字号缩放事件到达
        assert!(store.refresh_cell_size(new_cell));
        assert!(store.get_memory_sequence(url_a).is_none());

        // 模拟后台线程仍持有旧快照 old_cell 完成磁盘命中读取与 raw 转码：必须识别为 StaleCell / committed=false
        assert_eq!(
            store.load_or_transcode_from_disk(url_a, old_cell),
            DiskCacheResult::StaleCell
        );
        let (stale_enc_b, committed_b) =
            store.encode_and_cache_raw(url_b.to_string(), &hash_b, &png, old_cell);
        assert!(!committed_b, "stale snapshot must not commit to encoded_mem");
        assert!(
            stale_enc_b
                .expect("stale raw encode still encodes old size")
                .contains("\"1;1;20;20")
        );

        // 严禁污染新尺寸的磁盘缓存目录与内存缓存
        let new_dir = dir.path().join("encoded").join("sixel_v2_14x28");
        assert!(
            !new_dir.join(format!("{hash_a}.seq")).exists(),
            "stale cell snapshot must not write into new cell disk dir"
        );
        assert!(
            !new_dir.join(format!("{hash_b}.seq")).exists(),
            "stale raw encode must not write into new cell disk dir"
        );
        let old_dir = dir.path().join("encoded").join("sixel_v2_10x20");
        assert!(
            fs::read_to_string(old_dir.join(format!("{hash_b}.seq")))
                .unwrap()
                .contains("\"1;1;20;20")
        );
        assert!(store.get_memory_sequence(url_a).is_none());
        assert!(store.get_memory_sequence(url_b).is_none());
        assert!(!store.is_known_in_memory(url_a));
        assert!(!store.is_known_in_memory(url_b));
        assert!(!store.insert_encoded_mem_if_cell_matches(url_b.to_string(), None, old_cell));
        assert!(!store.is_known_in_memory(url_b));

        // 随后正常查询应按新尺寸重编并写入新尺寸目录和内存
        let seq_a_new = store
            .get_cached_sequence(url_a)
            .expect("new cell should re-encode url_a");
        let seq_b_new = store
            .get_cached_sequence(url_b)
            .expect("new cell should re-encode url_b");
        assert!(seq_a_new.contains("\"1;1;28;28"));
        assert!(seq_b_new.contains("\"1;1;28;28"));
        assert_eq!(store.get_memory_sequence(url_a), Some(seq_a_new.clone()));
        assert_eq!(store.get_memory_sequence(url_b), Some(seq_b_new.clone()));
        assert!(
            fs::read_to_string(new_dir.join(format!("{hash_a}.seq")))
                .unwrap()
                .contains("\"1;1;28;28")
        );
        assert!(
            fs::read_to_string(new_dir.join(format!("{hash_b}.seq")))
                .unwrap()
                .contains("\"1;1;28;28")
        );
    }

    #[test]
    fn concurrent_resize_and_prefetch_never_poisons_disk_or_memory_cache() {
        let dir = tempfile::tempdir().unwrap();
        let sizes = [
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            CellPixelSize {
                cell_w: 12,
                cell_h: 24,
            },
            CellPixelSize {
                cell_w: 14,
                cell_h: 28,
            },
            CellPixelSize {
                cell_w: 16,
                cell_h: 32,
            },
        ];
        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            sizes[0],
            false,
        ));
        let png = make_test_png(48, 48);
        let urls: Vec<String> = (0..4)
            .map(|i| format!("https://example.com/concurrent_resize_{i}.png"))
            .collect();
        for u in &urls {
            store.seed_raw_png(u, &png);
        }

        std::thread::scope(|s| {
            let store_resizer = Arc::clone(&store);
            s.spawn(move || {
                for step in 0..40 {
                    let next = sizes[(step + 1) % sizes.len()];
                    let _ = store_resizer.refresh_cell_size(next);
                    std::thread::yield_now();
                }
            });

            for worker in 0..4 {
                let store_w = Arc::clone(&store);
                let urls_ref = &urls;
                s.spawn(move || {
                    for iter in 0..30 {
                        let url = &urls_ref[(worker + iter) % urls_ref.len()];
                        let _ = store_w.fetch_and_encode_one(url);
                        let _ = store_w.get_cached_sequence(url);
                    }
                });
            }
        });

        // 1. 磁盘上每个尺寸子目录中的所有序列必须严格匹配该目录声明的像素尺寸
        let encoded_root = dir.path().join("encoded");
        if let Ok(entries) = fs::read_dir(&encoded_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(dims) = name.strip_prefix("sixel_v2_") else {
                    continue;
                };
                let (w_str, h_str) = dims.split_once('x').unwrap();
                let expected_px: u32 = (w_str.parse::<u32>().unwrap() * 2)
                    .min(h_str.parse::<u32>().unwrap());
                let expected_hdr = format!("\"1;1;{expected_px};{expected_px}");
                for file in fs::read_dir(entry.path()).unwrap().flatten() {
                    let content = fs::read_to_string(file.path()).unwrap();
                    assert!(
                        content.contains(&expected_hdr),
                        "disk cache {name} poisoned with mismatched sequence: {content:?}"
                    );
                }
            }
        }

        // 2. 内存中残留的任意序列必须严格匹配最终的 cell_size()
        let final_cell = store.cell_size();
        let expected_mem_px = (final_cell.cell_w as u32 * 2).min(final_cell.cell_h as u32);
        let expected_mem_hdr = format!("\"1;1;{expected_mem_px};{expected_mem_px}");
        for u in &urls {
            if let Some(seq) = store.get_memory_sequence(u) {
                assert!(
                    seq.contains(&expected_mem_hdr),
                    "encoded_mem for {u} poisoned after resize: final_cell={final_cell:?}, seq={seq:?}"
                );
            }
        }
    }

    #[test]
    fn fetch_and_encode_one_over_mock_http_handles_concurrent_resize_and_rejects_corrupt_raw_cache()
    {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let old_cell = CellPixelSize {
            cell_w: 10,
            cell_h: 20,
        };
        let new_cell = CellPixelSize {
            cell_w: 14,
            cell_h: 28,
        };
        let png = make_test_png(48, 48);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (req_arrived_tx, req_arrived_rx) = mpsc::channel::<()>();
        let (release_resp_tx, release_resp_rx) = mpsc::channel::<()>();

        let srv_png = png.clone();
        let srv_handle = std::thread::spawn(move || {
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
                if first.starts_with("GET /resize_http.png ") {
                    // 通知主线程在 HTTP 下载进行中触发终端缩放，再放行响应
                    req_arrived_tx.send(()).unwrap();
                    release_resp_rx.recv().unwrap();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        srv_png.len()
                    )
                    .unwrap();
                    stream.write_all(&srv_png).unwrap();
                } else if first.starts_with("GET /corrupt_200.png ") {
                    let html = b"<html><body>temporary error</body></html>";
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

        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            old_cell,
            true,
        ));
        let url_good = format!("{base}/resize_http.png");
        let url_bad = format!("{base}/corrupt_200.png");

        let store_worker = Arc::clone(&store);
        let url_good_w = url_good.clone();
        let worker = std::thread::spawn(move || store_worker.fetch_and_encode_one(&url_good_w));

        // 在 HTTP 下载返回前并发触发 Sixel 单元格尺寸变化
        req_arrived_rx.recv().unwrap();
        assert!(store.refresh_cell_size(new_cell));
        release_resp_tx.send(()).unwrap();

        let encoded = worker
            .join()
            .unwrap()
            .expect("post-download snapshot must encode at new_cell");
        assert!(
            encoded.contains("\"1;1;28;28"),
            "expected new_cell 28x28 sequence, got: {encoded:?}"
        );
        assert_eq!(store.get_memory_sequence(&url_good), Some(encoded));

        let hash_good = url_sha256_hex(&url_good);
        assert!(
            !dir.path()
                .join("encoded")
                .join("sixel_v2_10x20")
                .join(format!("{hash_good}.seq"))
                .exists(),
            "old cell dir must not be populated when resize occurred during download"
        );
        assert!(
            fs::read_to_string(
                dir.path()
                    .join("encoded")
                    .join("sixel_v2_14x28")
                    .join(format!("{hash_good}.seq"))
            )
            .unwrap()
            .contains("\"1;1;28;28")
        );
        assert!(dir.path().join("raw").join(format!("{hash_good}.png")).exists());

        // HTTP 200 非图像 HTML 响应：内存记为失败以防同会话重试风暴，但绝不落盘污染 raw 缓存
        assert!(store.fetch_and_encode_one(&url_bad).is_none());
        assert!(store.is_known_in_memory(&url_bad));
        let hash_bad = url_sha256_hex(&url_bad);
        assert!(
            !dir.path()
                .join("raw")
                .join(format!("{hash_bad}.png"))
                .exists(),
            "corrupt HTTP 200 payload must not poison raw disk cache"
        );

        srv_handle.join().unwrap();
    }
}
