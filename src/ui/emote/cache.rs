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
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const EMOTE_HTTP_TIMEOUT_SECS: u64 = 5;
const MAX_EMOTE_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PREFETCH_WORKERS: usize = 8;
const INDEX_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;
const INDEX_CACHE_FILENAME: &str = "index_pkg1.json";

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
    if resp.status_code >= 400 {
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

fn download_image_bytes(url: &str) -> Option<Vec<u8>> {
    let resp = minreq::get(url)
        .with_timeout(EMOTE_HTTP_TIMEOUT_SECS)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Referer", "https://www.bilibili.com/")
        .send()
        .ok()?;
    if resp.status_code >= 400 {
        return None;
    }
    let bytes = resp.into_bytes();
    if bytes.is_empty() || bytes.len() > MAX_EMOTE_IMAGE_BYTES {
        return None;
    }
    Some(bytes)
}

/// 线程安全的表情原图与编码序列双层缓存（内存 + 磁盘 `~/.cache/bit/emotes/`）
pub struct EmoteStore {
    cache_dir: Option<PathBuf>,
    protocol: EmoteProtocol,
    cell: CellPixelSize,
    allow_network: bool,
    encoded_mem: RwLock<HashMap<String, Option<String>>>,
    fallback_index: RwLock<Option<HashMap<String, String>>>,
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
            cell,
            allow_network,
            encoded_mem: RwLock::new(HashMap::new()),
            fallback_index: RwLock::new(None),
        }
    }

    pub fn protocol(&self) -> EmoteProtocol {
        self.protocol
    }

    pub fn cell(&self) -> CellPixelSize {
        self.cell
    }

    fn proto_cache_subdir(&self) -> Option<String> {
        match self.protocol {
            EmoteProtocol::Sixel => Some(format!("sixel_{}x{}", self.cell.cell_w, self.cell.cell_h)),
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

    fn encoded_cache_path(&self, url_hash: &str) -> Option<PathBuf> {
        let subdir = self.proto_cache_subdir()?;
        self.cache_dir
            .as_ref()
            .map(|root| root.join("encoded").join(subdir).join(format!("{url_hash}.seq")))
    }

    fn index_cache_path(&self) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|root| root.join(INDEX_CACHE_FILENAME))
    }

    fn encode_for_protocol(&self, png_bytes: &[u8]) -> Option<String> {
        match self.protocol {
            EmoteProtocol::Sixel => encode_sixel_inline(png_bytes, self.cell),
            EmoteProtocol::Kitty => encode_kitty_inline(png_bytes),
            EmoteProtocol::ITerm2 => encode_iterm2_inline(png_bytes),
            EmoteProtocol::Text | EmoteProtocol::Plain => None,
        }
    }

    /// 仅查内存与本地磁盘缓存（不发起网络请求；适合 TUI 渲染热路径）
    pub fn get_cached_sequence(&self, raw_url: &str) -> Option<String> {
        if !self.protocol.is_graphical() {
            return None;
        }
        let url = normalize_emote_url(raw_url)?;

        if let Some(entry) = self
            .encoded_mem
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&url)
        {
            return entry.clone();
        }

        let hash = url_sha256_hex(&url);

        // 1. 优先命中已按当前协议与单元格尺寸编码好的磁盘序列缓存
        if let Some(enc_path) = self.encoded_cache_path(&hash)
            && let Ok(seq) = fs::read_to_string(&enc_path)
            && !seq.is_empty()
        {
            self.encoded_mem
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(url, Some(seq.clone()));
            return Some(seq);
        }

        // 2. 若命中原图缓存，进程内纯代码转码并回写编码缓存
        if let Some(raw_path) = self.raw_cache_path(&hash)
            && let Ok(raw_bytes) = fs::read(&raw_path)
            && !raw_bytes.is_empty()
        {
            let encoded = self.encode_for_protocol(&raw_bytes);
            if let Some(ref seq) = encoded
                && let Some(enc_path) = self.encoded_cache_path(&hash)
            {
                let _ = write_atomic(&enc_path, seq.as_bytes());
            }
            self.encoded_mem
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(url, encoded.clone());
            return encoded;
        }

        None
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
        if let Some(hit) = self.get_cached_sequence(&url) {
            return Some(hit);
        }
        if self.is_known_in_memory(&url) {
            return None;
        }
        if !self.allow_network {
            self.encoded_mem
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(url, None);
            return None;
        }

        let hash = url_sha256_hex(&url);
        let raw_bytes = match download_image_bytes(&url) {
            Some(b) => b,
            None => {
                self.encoded_mem
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(url, None);
                return None;
            }
        };

        if let Some(raw_path) = self.raw_cache_path(&hash) {
            let _ = write_atomic(&raw_path, &raw_bytes);
        }

        let encoded = self.encode_for_protocol(&raw_bytes);
        if let Some(ref seq) = encoded
            && let Some(enc_path) = self.encoded_cache_path(&hash)
        {
            let _ = write_atomic(&enc_path, seq.as_bytes());
        }
        self.encoded_mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url, encoded.clone());
        encoded
    }

    /// 并发预取一批未命中缓存的表情 URL（最多 8 并发），全部就绪后返回
    pub fn prefetch_urls<'a, I>(&self, urls: I)
    where
        I: IntoIterator<Item = &'a str>,
    {
        if !self.protocol.is_graphical() {
            return;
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
            if self.get_cached_sequence(&url).is_some() || self.is_known_in_memory(&url) {
                continue;
            }
            missing.push(url);
        }

        if missing.is_empty() {
            return;
        }
        if !self.allow_network {
            let mut guard = self.encoded_mem.write().unwrap_or_else(|e| e.into_inner());
            for url in missing {
                guard.entry(url).or_insert(None);
            }
            return;
        }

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
                        let _ = self.fetch_and_encode_one(&missing[idx]);
                    }
                });
            }
        });
    }

    /// 查询免登录「小黄脸」兜底索引（`allow_fetch` 控制未命中磁盘时是否发起网络拉取）
    pub fn lookup_fallback_url(&self, token: &str, allow_fetch: bool) -> Option<String> {
        {
            let guard = self
                .fallback_index
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref map) = *guard {
                return map.get(token).cloned();
            }
        }

        // 先尝试读磁盘索引缓存
        let mut stale_disk_map: Option<HashMap<String, String>> = None;
        if let Some(path) = self.index_cache_path()
            && let Ok(content) = fs::read_to_string(&path)
            && let Ok(cached) = serde_json::from_str::<CachedEmoteIndex>(&content)
            && !cached.emotes.is_empty()
        {
            let age = now_unix_secs().saturating_sub(cached.fetched_at);
            if age < INDEX_CACHE_TTL_SECS {
                let res = cached.emotes.get(token).cloned();
                let mut guard = self
                    .fallback_index
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some(cached.emotes);
                return res;
            }
            stale_disk_map = Some(cached.emotes);
        }

        if !allow_fetch || !self.allow_network {
            if let Some(stale) = stale_disk_map {
                let res = stale.get(token).cloned();
                let mut guard = self
                    .fallback_index
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some(stale);
                return res;
            }
            return None;
        }

        let fetched = fetch_anonymous_small_yellow_face_index();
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
            None => stale_disk_map.unwrap_or_default(),
        };

        let res = resolved_map.get(token).cloned();
        let mut guard = self
            .fallback_index
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(resolved_map);
        res
    }

    /// 预热免登录小黄脸索引（适合后台线程或批量预取阶段提前加载，避免渲染阶段阻塞）
    pub fn ensure_fallback_index_loaded(&self) {
        let _ = self.lookup_fallback_url("[doge]", true);
    }

    #[cfg(test)]
    pub(crate) fn seed_fallback_index(&self, map: HashMap<String, String>) {
        let mut guard = self
            .fallback_index
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(map);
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
}
