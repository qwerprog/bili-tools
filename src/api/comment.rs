use crate::api::client::DEFAULT_USER_AGENT;
use crate::auth::cookies::Cookies;
use crate::error::{BiliLiveError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// B 站单条评论最多可附加的图片数量
pub const MAX_COMMENT_IMAGES: usize = 9;
/// B 站评论图片单张文件体积上限（20 MiB）
pub const MAX_COMMENT_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn option_reply_control_is_empty(v: &Option<ReplyControl>) -> bool {
    v.as_ref().is_none_or(ReplyControl::is_empty)
}

fn option_up_action_is_empty(v: &Option<ReplyUpAction>) -> bool {
    v.as_ref().is_none_or(ReplyUpAction::is_empty)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommentPageInfo {
    #[serde(default)]
    pub num: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub acount: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyLevelInfo {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub current_level: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyMember {
    #[serde(default)]
    pub uname: String,
    #[serde(default)]
    pub mid: String,
    #[serde(default)]
    pub level_info: ReplyLevelInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyPicture {
    #[serde(default)]
    pub img_src: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub img_width: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub img_height: u32,
}

/// 已上传至 B 站 BFS 图床的评论图片元数据（用于 `POST /x/v2/reply/add` 的 `pictures` 参数）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadedCommentPicture {
    pub img_src: String,
    pub img_width: u32,
    pub img_height: u32,
    pub img_size: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReplyEmote {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub text: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub url: String,
}

/// 容错反序列化 `content.emote`：兼容 `null`、空数组 `[]`、以及个别异常条目，避免单一表情字段畸形导致整页评论解析失败
fn deserialize_emote_map<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, ReplyEmote>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    let Some(obj) = val.as_object() else {
        return Ok(HashMap::new());
    };
    let mut map = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if let Ok(em) = serde_json::from_value::<ReplyEmote>(v.clone()) {
            map.insert(k.clone(), em);
        }
    }
    Ok(map)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyContent {
    #[serde(default)]
    pub message: String,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pictures: Vec<ReplyPicture>,
    /// B 站评论接口返回的 `[表情名] -> PNG URL` 映射；仅用于终端内联渲染，序列化 JSON 时跳过以保持精简
    #[serde(default, deserialize_with = "deserialize_emote_map", skip_serializing)]
    pub emote: HashMap<String, ReplyEmote>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyControl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_desc: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_false"
    )]
    pub up_reply: bool,
}

impl ReplyControl {
    pub fn is_empty(&self) -> bool {
        self.location.as_deref().is_none_or(|s| s.trim().is_empty())
            && self
                .time_desc
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && !self.up_reply
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyUpAction {
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_false"
    )]
    pub like: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_false"
    )]
    pub reply: bool,
}

impl ReplyUpAction {
    pub fn is_empty(&self) -> bool {
        !self.like && !self.reply
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyItem {
    #[serde(default)]
    pub rpid: i64,
    #[serde(default)]
    pub oid: i64,
    #[serde(default)]
    pub mid: i64,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_zero_i64"
    )]
    pub root: i64,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_zero_i64"
    )]
    pub parent: i64,
    #[serde(default)]
    pub member: Option<ReplyMember>,
    #[serde(default)]
    pub content: ReplyContent,
    #[serde(default)]
    pub like: u64,
    #[serde(default)]
    pub rcount: u64,
    #[serde(default)]
    pub action: u32,
    #[serde(default)]
    pub ctime: i64,
    #[serde(default, skip_serializing_if = "option_reply_control_is_empty")]
    pub reply_control: Option<ReplyControl>,
    #[serde(default, skip_serializing_if = "option_up_action_is_empty")]
    pub up_action: Option<ReplyUpAction>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub replies: Vec<ReplyItem>,
}

impl ReplyItem {
    pub fn author_name(&self) -> &str {
        self.member
            .as_ref()
            .map(|m| m.uname.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("匿名用户")
    }

    pub fn author_level(&self) -> Option<u32> {
        self.member
            .as_ref()
            .map(|m| m.level_info.current_level)
            .filter(|&lv| lv > 0)
    }

    pub fn location_short(&self) -> Option<&str> {
        let loc = self.reply_control.as_ref()?.location.as_deref()?;
        let trimmed = loc
            .trim()
            .strip_prefix("IP属地：")
            .or_else(|| loc.trim().strip_prefix("IP属地:"))
            .unwrap_or(loc.trim())
            .trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    pub fn is_up(&self, upper_mid: Option<i64>) -> bool {
        upper_mid.is_some_and(|u| u > 0 && self.mid == u)
    }

    pub fn is_up_liked(&self) -> bool {
        self.up_action.as_ref().is_some_and(|ua| ua.like)
    }

    pub fn is_up_replied(&self) -> bool {
        self.up_action.as_ref().is_some_and(|ua| ua.reply)
            || self.reply_control.as_ref().is_some_and(|rc| rc.up_reply)
    }

    pub fn is_liked(&self) -> bool {
        self.action == 1
    }

    pub fn clean_message(&self) -> String {
        crate::utils::string::unescape_html_entities(self.content.message.trim())
    }

    /// 提取本条评论 `content.emote` 中的 `[表情名] -> PNG URL` 映射（保留去空白后的键与 `text` 别名，且非空 URL 优先）
    pub fn emote_map(&self) -> HashMap<String, String> {
        let mut map: HashMap<String, String> = HashMap::with_capacity(self.content.emote.len());
        let mut insert_prefer_non_empty = |name: &str, url: &str| {
            if name.is_empty() {
                return;
            }
            match map.get_mut(name) {
                Some(existing) => {
                    if existing.is_empty() && !url.is_empty() {
                        *existing = url.to_string();
                    }
                }
                None => {
                    map.insert(name.to_string(), url.to_string());
                }
            }
        };
        for (key, em) in &self.content.emote {
            let key_name = key.trim();
            let text_name = em.text.trim();
            let url = em.url.trim();
            insert_prefer_non_empty(key_name, url);
            if text_name != key_name {
                insert_prefer_non_empty(text_name, url);
            }
        }
        map
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommentUpper {
    #[serde(default)]
    pub mid: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<Box<ReplyItem>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommentTop {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper: Option<Box<ReplyItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin: Option<Box<ReplyItem>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommentPageData {
    #[serde(default)]
    pub page: CommentPageInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper: Option<CommentUpper>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<CommentTop>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub replies: Vec<ReplyItem>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub hots: Vec<ReplyItem>,
    #[serde(skip)]
    pub raw: Value,
}

impl CommentPageData {
    pub fn upper_mid(&self) -> Option<i64> {
        self.upper.as_ref().map(|u| u.mid).filter(|&m| m > 0)
    }

    pub fn pinned_reply(&self) -> Option<&ReplyItem> {
        self.upper
            .as_ref()
            .and_then(|u| u.top.as_deref())
            .or_else(|| self.top.as_ref().and_then(|t| t.upper.as_deref()))
            .or_else(|| self.top.as_ref().and_then(|t| t.admin.as_deref()))
            .filter(|r| r.rpid > 0)
    }

    /// 收集当前评论页（含置顶评论与内嵌楼中楼）所有消息与表情映射，供整页并发预取使用
    pub fn collect_emote_prefetch_entries(&self) -> Vec<(String, HashMap<String, String>)> {
        let mut entries = Vec::new();
        let mut push_reply = |r: &ReplyItem| {
            entries.push((r.clean_message(), r.emote_map()));
            for sub in &r.replies {
                entries.push((sub.clean_message(), sub.emote_map()));
            }
        };
        if let Some(pinned) = self.pinned_reply() {
            push_reply(pinned);
        }
        for r in &self.replies {
            push_reply(r);
        }
        entries
    }

    /// 收集当前评论页（含置顶与楼中楼）所有评论配图 URL，供并发预取缩略图
    pub fn collect_picture_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        let mut push_pics = |r: &ReplyItem| {
            for p in &r.content.pictures {
                let s = p.img_src.trim();
                if !s.is_empty() {
                    urls.push(s.to_string());
                }
            }
            for sub in &r.replies {
                for p in &sub.content.pictures {
                    let s = p.img_src.trim();
                    if !s.is_empty() {
                        urls.push(s.to_string());
                    }
                }
            }
        };
        if let Some(pinned) = self.pinned_reply() {
            push_pics(pinned);
        }
        for r in &self.replies {
            push_pics(r);
        }
        urls
    }
}

fn map_comment_api_error(code: i64, msg: &str, action: &str) -> BiliLiveError {
    match code {
        -101 | -111 | -403 => BiliLiveError::Auth(format!("{action}失败 ({code}): {msg}")),
        12002 | 12052 => BiliLiveError::Api(format!(
            "{action}失败 ({code}): 评论区已关闭或禁止操作 ({msg})"
        )),
        12006 => BiliLiveError::Api(format!(
            "{action}失败 (12006): 当前视频下不存在该评论 RPID（请先运行 `bit video comments <VIDEO>` 查看真实的评论 RPID）"
        )),
        _ => BiliLiveError::Api(format!("{action}失败 ({code}): {msg}")),
    }
}

/// 获取视频评论列表 (`GET /x/v2/reply`)
pub fn get_comments(
    aid: i64,
    page: u32,
    sort: &str,
    cookies: Option<&Cookies>,
) -> Result<CommentPageData> {
    let url = format!(
        "{}/x/v2/reply?type=1&oid={}&pn={}&ps=20&sort={}",
        crate::api::client::api_base_url(),
        aid,
        page,
        sort
    );
    let referer = format!("https://www.bilibili.com/video/av{aid}");
    let mut req = crate::api::client::get(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Referer", &referer);

    if let Some(c) = cookies {
        let header = c.cookie_header();
        if !header.is_empty() {
            req = req.with_header("Cookie", header);
        }
    }

    let resp = req.send()?;
    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "获取评论失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "获取评论"));
    }

    if json["data"].is_null() {
        return Ok(CommentPageData::default());
    }
    let raw_data = json["data"].clone();
    let mut data: CommentPageData = serde_json::from_value(raw_data.clone())?;
    data.raw = raw_data;
    Ok(data)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubReplyPageData {
    #[serde(default)]
    pub page: CommentPageInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper: Option<CommentUpper>,
    #[serde(default)]
    pub root: Option<ReplyItem>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub replies: Vec<ReplyItem>,
    #[serde(skip)]
    pub raw: Value,
}

impl SubReplyPageData {
    pub fn upper_mid(&self) -> Option<i64> {
        self.upper.as_ref().map(|u| u.mid).filter(|&m| m > 0)
    }

    pub fn collect_emote_prefetch_entries(&self) -> Vec<(String, HashMap<String, String>)> {
        let mut entries = Vec::with_capacity(self.replies.len() + 1);
        if let Some(ref root) = self.root {
            entries.push((root.clean_message(), root.emote_map()));
        }
        for r in &self.replies {
            entries.push((r.clean_message(), r.emote_map()));
        }
        entries
    }

    /// 收集楼中楼页（含根评论与子回复）所有评论配图 URL
    pub fn collect_picture_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        if let Some(ref root) = self.root {
            for p in &root.content.pictures {
                let s = p.img_src.trim();
                if !s.is_empty() {
                    urls.push(s.to_string());
                }
            }
        }
        for r in &self.replies {
            for p in &r.content.pictures {
                let s = p.img_src.trim();
                if !s.is_empty() {
                    urls.push(s.to_string());
                }
            }
        }
        urls
    }
}

/// 获取指定根评论下的楼中楼二级回复列表 (`GET /x/v2/reply/reply`)
pub fn get_sub_replies(
    aid: i64,
    root_rpid: i64,
    page: u32,
    cookies: Option<&Cookies>,
) -> Result<SubReplyPageData> {
    let url = format!(
        "{}/x/v2/reply/reply?type=1&oid={}&root={}&pn={}&ps=20",
        crate::api::client::api_base_url(),
        aid,
        root_rpid,
        page
    );
    let referer = format!("https://www.bilibili.com/video/av{aid}");
    let mut req = crate::api::client::get(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Referer", &referer);

    if let Some(c) = cookies {
        let header = c.cookie_header();
        if !header.is_empty() {
            req = req.with_header("Cookie", header);
        }
    }

    let resp = req.send()?;
    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "获取楼中楼回复失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "获取楼中楼回复"));
    }

    if json["data"].is_null() {
        return Ok(SubReplyPageData::default());
    }
    let raw_data = json["data"].clone();
    let mut data: SubReplyPageData = serde_json::from_value(raw_data.clone())?;
    data.raw = raw_data;
    Ok(data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImageFormat {
    mime: &'static str,
    ext: &'static str,
}

fn detect_comment_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat {
            mime: "image/png",
            ext: "png",
        })
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat {
            mime: "image/jpeg",
            ext: "jpg",
        })
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat {
            mime: "image/gif",
            ext: "gif",
        })
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat {
            mime: "image/webp",
            ext: "webp",
        })
    } else {
        None
    }
}

fn inspect_comment_image_file(path: &Path) -> Result<ImageFormat> {
    let meta = std::fs::metadata(path)
        .map_err(|e| BiliLiveError::Input(format!("无法读取评论图片 '{}': {e}", path.display())))?;
    if !meta.is_file() {
        return Err(BiliLiveError::Input(format!(
            "评论图片不是有效文件: {}",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(BiliLiveError::Input(format!(
            "评论图片为空文件: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_COMMENT_IMAGE_BYTES {
        return Err(BiliLiveError::Input(format!(
            "评论图片超过 20MB 上限: {}",
            path.display()
        )));
    }

    let mut file = std::fs::File::open(path)
        .map_err(|e| BiliLiveError::Input(format!("无法打开评论图片 '{}': {e}", path.display())))?;
    let mut header = [0u8; 16];
    let n = file
        .read(&mut header)
        .map_err(|e| BiliLiveError::Input(format!("读取评论图片失败 '{}': {e}", path.display())))?;
    detect_comment_image_format(&header[..n]).ok_or_else(|| {
        BiliLiveError::Input(format!(
            "评论图片格式不受支持（仅支持 jpg/png/gif/webp）: {}",
            path.display()
        ))
    })
}

/// 本地校验待附加评论图片列表（数量上限、文件存在性、体积上限及格式魔数），在鉴权与网络请求前快速失败
pub fn validate_comment_images(paths: &[PathBuf]) -> Result<()> {
    if paths.len() > MAX_COMMENT_IMAGES {
        return Err(BiliLiveError::Input(format!(
            "单条评论最多附加 {MAX_COMMENT_IMAGES} 张图片，当前传入 {} 张",
            paths.len()
        )));
    }
    for path in paths {
        let _ = inspect_comment_image_file(path)?;
    }
    Ok(())
}

fn sanitize_upload_filename(path: &Path, fallback_ext: &str) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\' && c != '/' && c != ';')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        format!("image.{fallback_ext}")
    } else {
        trimmed.to_string()
    }
}

fn build_bfs_upload_multipart_body(
    boundary: &str,
    csrf: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 512);
    for (name, value) in [("biz", "new_dyn"), ("category", "daily"), ("csrf", csrf)] {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file_up\"; filename=\"{filename}\"\r\n\
             Content-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 上传本地图片到 B 站 BFS 图床 (`POST /x/dynamic/feed/draw/upload_bfs`)，返回评论 `pictures` 所需元数据
pub fn upload_comment_image(cookies: &Cookies, path: &Path) -> Result<UploadedCommentPicture> {
    let _ = inspect_comment_image_file(path)?;
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() {
        return Err(BiliLiveError::Input(format!(
            "评论图片为空文件: {}",
            path.display()
        )));
    }
    if bytes.len() as u64 > MAX_COMMENT_IMAGE_BYTES {
        return Err(BiliLiveError::Input(format!(
            "评论图片超过 20MB 上限: {}",
            path.display()
        )));
    }
    let format = detect_comment_image_format(&bytes).ok_or_else(|| {
        BiliLiveError::Input(format!(
            "评论图片格式不受支持（仅支持 jpg/png/gif/webp）: {}",
            path.display()
        ))
    })?;

    let filename = sanitize_upload_filename(path, format.ext);
    let boundary = format!("----bit-comment-{}", uuid::Uuid::new_v4().simple());
    let body = build_bfs_upload_multipart_body(
        &boundary,
        &cookies.bili_jct,
        &filename,
        format.mime,
        &bytes,
    );

    let url = format!(
        "{}/x/dynamic/feed/draw/upload_bfs",
        crate::api::client::api_base_url()
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let resp = crate::api::client::post(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Origin", "https://www.bilibili.com")
        .with_header("Referer", "https://www.bilibili.com/")
        .with_header("Content-Type", &content_type)
        .with_header("Cookie", cookies.cookie_header())
        .with_body(body)
        .send()?;

    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "上传评论图片失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "上传评论图片"));
    }

    let data = &json["data"];
    let img_src = data["image_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BiliLiveError::Parse("上传评论图片响应缺少 image_url 字段".to_string()))?
        .to_string();
    let img_width = data["image_width"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let img_height = data["image_height"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let img_size = data["img_size"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| (bytes.len() as f64) / 1024.0);

    Ok(UploadedCommentPicture {
        img_src,
        img_width,
        img_height,
        img_size,
    })
}

/// 发布评论或回复 (`POST /x/v2/reply/add`)
pub fn post_comment(
    cookies: &Cookies,
    aid: i64,
    message: &str,
    root: Option<i64>,
    parent: Option<i64>,
) -> Result<Value> {
    post_comment_with_pictures(cookies, aid, message, root, parent, &[])
}

/// 发布带图评论或回复 (`POST /x/v2/reply/add`)
pub fn post_comment_with_pictures(
    cookies: &Cookies,
    aid: i64,
    message: &str,
    root: Option<i64>,
    parent: Option<i64>,
    pictures: &[UploadedCommentPicture],
) -> Result<Value> {
    if message.trim().is_empty() {
        return Err(BiliLiveError::Input("评论内容不能为空".to_string()));
    }
    if pictures.len() > MAX_COMMENT_IMAGES {
        return Err(BiliLiveError::Input(format!(
            "单条评论最多附加 {MAX_COMMENT_IMAGES} 张图片，当前传入 {} 张",
            pictures.len()
        )));
    }

    let aid_str = aid.to_string();
    let mut params: Vec<(&str, String)> = vec![
        ("type", "1".to_string()),
        ("oid", aid_str),
        ("message", message.to_string()),
        ("plat", "1".to_string()),
        ("csrf", cookies.bili_jct.clone()),
    ];
    if let Some(r) = root {
        params.push(("root", r.to_string()));
    }
    if let Some(p) = parent {
        params.push(("parent", p.to_string()));
    }
    if !pictures.is_empty() {
        let pictures_json =
            serde_json::to_string(pictures).map_err(|e| BiliLiveError::Parse(e.to_string()))?;
        params.push(("pictures", pictures_json));
    }

    let body =
        serde_urlencoded::to_string(&params).map_err(|e| BiliLiveError::Parse(e.to_string()))?;

    let referer = format!("https://www.bilibili.com/video/av{aid}");
    let url = format!("{}/x/v2/reply/add", crate::api::client::api_base_url());
    let resp = crate::api::client::post(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Content-Type", "application/x-www-form-urlencoded")
        .with_header("Referer", &referer)
        .with_header("Cookie", cookies.cookie_header())
        .with_body(body)
        .send()?;

    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "发布评论失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "发布评论"));
    }

    Ok(json["data"].clone())
}

/// 点赞或取消点赞评论 (`POST /x/v2/reply/action`)
pub fn like_comment(cookies: &Cookies, aid: i64, rpid: i64, cancel: bool) -> Result<()> {
    if rpid <= 0 {
        return Err(BiliLiveError::Input("评论 rpid 必须大于 0".to_string()));
    }

    let aid_str = aid.to_string();
    let rpid_str = rpid.to_string();
    let action_str = if cancel { "0" } else { "1" };
    let params = [
        ("type", "1"),
        ("oid", aid_str.as_str()),
        ("rpid", rpid_str.as_str()),
        ("action", action_str),
        ("csrf", cookies.bili_jct.as_str()),
    ];

    let body =
        serde_urlencoded::to_string(params).map_err(|e| BiliLiveError::Parse(e.to_string()))?;

    let referer = format!("https://www.bilibili.com/video/av{aid}");
    let url = format!("{}/x/v2/reply/action", crate::api::client::api_base_url());
    let resp = crate::api::client::post(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Content-Type", "application/x-www-form-urlencoded")
        .with_header("Referer", &referer)
        .with_header("Cookie", cookies.cookie_header())
        .with_body(body)
        .send()?;

    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "评论点赞操作失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "评论点赞操作"));
    }

    Ok(())
}

/// 删除评论 (`POST /x/v2/reply/del`)
pub fn delete_comment(cookies: &Cookies, aid: i64, rpid: i64) -> Result<()> {
    if rpid <= 0 {
        return Err(BiliLiveError::Input("评论 rpid 必须大于 0".to_string()));
    }

    let aid_str = aid.to_string();
    let rpid_str = rpid.to_string();
    let params = [
        ("type", "1"),
        ("oid", aid_str.as_str()),
        ("rpid", rpid_str.as_str()),
        ("csrf", cookies.bili_jct.as_str()),
    ];

    let body =
        serde_urlencoded::to_string(params).map_err(|e| BiliLiveError::Parse(e.to_string()))?;

    let referer = format!("https://www.bilibili.com/video/av{aid}");
    let url = format!("{}/x/v2/reply/del", crate::api::client::api_base_url());
    let resp = crate::api::client::post(&url)
        .with_header("User-Agent", DEFAULT_USER_AGENT)
        .with_header("Content-Type", "application/x-www-form-urlencoded")
        .with_header("Referer", &referer)
        .with_header("Cookie", cookies.cookie_header())
        .with_body(body)
        .send()?;

    if resp.status_code >= 400 {
        return Err(BiliLiveError::Api(format!(
            "删除评论失败: HTTP {} {}",
            resp.status_code, resp.reason_phrase
        )));
    }
    let json: Value = serde_json::from_str(resp.as_str()?)?;
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = json["message"].as_str().unwrap_or("未知错误");
        return Err(map_comment_api_error(code, msg, "删除评论"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cookies() -> Cookies {
        Cookies {
            sessdata: "sess".to_string(),
            bili_jct: "csrf_tok".to_string(),
            dede_user_id: "123".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_comment_null_arrays_and_null_member_deserialize() {
        let raw = serde_json::json!({
            "page": { "num": 1, "size": 20, "count": 1, "acount": 1 },
            "replies": [
                {
                    "rpid": 1001,
                    "oid": 79677524,
                    "mid": 42,
                    "rcount": 0,
                    "like": 5,
                    "action": 0,
                    "ctime": 1700000000,
                    "member": null,
                    "content": { "message": "hello" },
                    "replies": null
                }
            ],
            "hots": null
        });
        let page: CommentPageData = serde_json::from_value(raw).unwrap();
        assert_eq!(page.replies.len(), 1);
        assert!(page.hots.is_empty());
        assert!(page.replies[0].member.is_none());
        assert!(page.replies[0].replies.is_empty());

        let raw_null_replies = serde_json::json!({
            "page": { "num": 1, "size": 20, "count": 0, "acount": 0 },
            "replies": null,
            "hots": null
        });
        let empty_page: CommentPageData = serde_json::from_value(raw_null_replies).unwrap();
        assert!(empty_page.replies.is_empty());
        let reserialized = serde_json::to_value(&empty_page).unwrap();
        assert_eq!(reserialized["replies"], serde_json::json!([]));
    }

    #[test]
    fn test_comment_error_mapping() {
        assert!(matches!(
            map_comment_api_error(-101, "未登录", "发布评论"),
            BiliLiveError::Auth(_)
        ));
        assert!(matches!(
            map_comment_api_error(-111, "csrf", "删除评论"),
            BiliLiveError::Auth(_)
        ));
        assert!(matches!(
            map_comment_api_error(-403, "denied", "删除评论"),
            BiliLiveError::Auth(_)
        ));
        let err = map_comment_api_error(12002, "closed", "发布评论");
        assert!(matches!(err, BiliLiveError::Api(_)));
        assert!(err.to_string().contains("12002"));
    }

    #[test]
    fn test_comment_http_roundtrip_mock() {
        use std::io::{BufRead, BufReader, Read as _, Write};
        use std::net::TcpListener;

        let _lock = crate::api::client::TEST_ENV_MUTEX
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

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        let handle = std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body_buf).unwrap();
                }
                let body_str = String::from_utf8_lossy(&body_buf);

                let resp = match idx {
                    0 => {
                        assert!(
                            first.starts_with(
                                "GET /x/v2/reply?type=1&oid=79677524&pn=2&ps=20&sort=2"
                            )
                        );
                        r#"{"code":0,"data":{"page":{"num":2,"size":20,"count":0,"acount":0},"replies":null,"hots":null}}"#
                    }
                    1 => {
                        assert!(first.starts_with("POST /x/v2/reply/add"));
                        assert!(body_str.contains("oid=79677524"));
                        assert!(body_str.contains("csrf=csrf_tok"));
                        assert!(body_str.contains("plat=1"));
                        r#"{"code":0,"data":{"rpid":999,"rpid_str":"999"}}"#
                    }
                    2 => {
                        assert!(first.starts_with("POST /x/v2/reply/action"));
                        assert!(body_str.contains("rpid=999"));
                        assert!(body_str.contains("action=1"));
                        r#"{"code":0,"message":"0"}"#
                    }
                    _ => {
                        assert!(first.starts_with("POST /x/v2/reply/del"));
                        assert!(body_str.contains("rpid=999"));
                        r#"{"code":-111,"message":"csrf 校验失败"}"#
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                )
                .unwrap();
            }
        });

        unsafe { std::env::set_var("BT_API_BASE_URL", &base) };
        let cookies = test_cookies();

        let list = get_comments(79677524, 2, "2", Some(&cookies)).unwrap();
        assert!(list.replies.is_empty());

        let posted = post_comment(&cookies, 79677524, "测试评论", None, None).unwrap();
        assert_eq!(posted["rpid"], 999);

        like_comment(&cookies, 79677524, 999, false).unwrap();

        let err = delete_comment(&cookies, 79677524, 999).unwrap_err();
        assert!(matches!(err, BiliLiveError::Auth(_)));

        // Validation guards before HTTP
        assert!(matches!(
            post_comment(&cookies, 79677524, "   ", None, None).unwrap_err(),
            BiliLiveError::Input(_)
        ));
        assert!(matches!(
            like_comment(&cookies, 79677524, 0, false).unwrap_err(),
            BiliLiveError::Input(_)
        ));
        assert!(matches!(
            delete_comment(&cookies, 79677524, -5).unwrap_err(),
            BiliLiveError::Input(_)
        ));

        handle.join().unwrap();
    }

    #[test]
    fn test_clean_json_strips_widget_bloat_and_preserves_raw() {
        let raw_payload = serde_json::json!({
            "page": { "num": 1, "size": 20, "count": 1, "acount": 2 },
            "upper": {
                "mid": 400880294,
                "top": {
                    "rpid": 9001,
                    "oid": 79677524,
                    "mid": 400880294,
                    "rcount": 0,
                    "like": 10,
                    "action": 0,
                    "ctime": 1700000000,
                    "member": {
                        "mid": "400880294",
                        "uname": "QwerProg",
                        "level_info": { "current_level": 6 },
                        "avatar_item": { "fallback_layers": { "layers": [] } },
                        "user_sailing": { "cardbg": {} },
                        "vip": { "label": {} }
                    },
                    "content": {
                        "message": "置顶公告 &amp; 说明",
                        "emote": { "[doge]": {} },
                        "pictures": [{ "img_src": "https://example.com/a.jpg", "img_width": 800, "img_height": 600 }]
                    },
                    "reply_control": { "location": "IP属地：江苏", "time_desc": "1小时前发布", "up_reply": false },
                    "up_action": { "like": false, "reply": false },
                    "track_info": "raw_track"
                }
            },
            "replies": [
                {
                    "rpid": 9002,
                    "oid": 79677524,
                    "mid": 123,
                    "rcount": 1,
                    "like": 3,
                    "action": 1,
                    "ctime": 1700000100,
                    "member": {
                        "mid": "123",
                        "uname": "路人甲",
                        "level_info": { "current_level": 5 },
                        "avatar_item": { "layers": [1, 2, 3] },
                        "user_sailing": { "pendant": {} },
                        "vip": { "type": 2 }
                    },
                    "content": {
                        "message": "支持",
                        "emote": { "[笑哭]": {} }
                    },
                    "reply_control": {},
                    "up_action": { "like": true, "reply": true }
                }
            ],
            "hots": null,
            "control": { "answer_guide_text": "noise" },
            "config": { "showadmin": 1 }
        });

        let mut page: CommentPageData = serde_json::from_value(raw_payload.clone()).unwrap();
        page.raw = raw_payload;

        let serialized = serde_json::to_value(&page).unwrap();
        let s_str = serde_json::to_string(&serialized).unwrap();
        for bloat in [
            "avatar_item",
            "fallback_layers",
            "user_sailing",
            "vip",
            "emote",
            "track_info",
            "answer_guide_text",
            "showadmin",
        ] {
            assert!(
                !s_str.contains(bloat),
                "unexpected bloat key {bloat}: {s_str}"
            );
        }
        assert!(serialized.get("control").is_none());
        assert!(serialized.get("config").is_none());

        // Empty up_action & empty reply_control omitted cleanly
        let top_obj = &serialized["upper"]["top"];
        assert!(top_obj.get("up_action").is_none());
        assert_eq!(
            top_obj["content"]["pictures"][0]["img_src"],
            "https://example.com/a.jpg"
        );

        let reply_obj = &serialized["replies"][0];
        assert!(reply_obj.get("reply_control").is_none());
        assert_eq!(reply_obj["up_action"]["like"], true);
        assert_eq!(reply_obj["up_action"]["reply"], true);

        // Raw preserves untouched payload
        assert!(page.raw["upper"]["top"]["member"]["avatar_item"].is_object());
        assert!(page.raw["replies"][0]["content"]["emote"].is_object());

        // Helper methods
        assert_eq!(page.upper_mid(), Some(400880294));
        let pinned = page.pinned_reply().unwrap();
        assert_eq!(pinned.rpid, 9001);
        assert_eq!(pinned.author_name(), "QwerProg");
        assert_eq!(pinned.author_level(), Some(6));
        assert_eq!(pinned.location_short(), Some("江苏"));
        assert!(pinned.is_up(page.upper_mid()));
        assert!(!pinned.is_up_liked());
        assert_eq!(pinned.clean_message(), "置顶公告 & 说明");

        let r2 = &page.replies[0];
        assert!(!r2.is_up(page.upper_mid()));
        assert!(r2.is_liked());
        assert!(r2.is_up_liked());
        assert!(r2.is_up_replied());
        assert_eq!(r2.location_short(), None);
    }

    #[test]
    fn test_emote_deserialization_tolerates_empty_array_and_null_fields() {
        let payload = serde_json::json!({
            "page": { "num": 1, "size": 20, "count": 2, "acount": 2 },
            "replies": [
                {
                    "rpid": 101,
                    "content": {
                        "message": "空数组兼容",
                        "emote": []
                    }
                },
                {
                    "rpid": 102,
                    "content": {
                        "message": "空字段兼容[doge]",
                        "emote": {
                            "[doge]": { "text": null, "url": null },
                            " [笑哭] ": { "text": " [别名_笑哭] ", "url": " https://i0.hdslb.com/bfs/emote/x.png " },
                            "[别名_笑哭]": { "text": "[别名_笑哭]", "url": "" },
                            "[异常]": "not_an_object"
                        }
                    }
                }
            ]
        });
        let page: CommentPageData = serde_json::from_value(payload).unwrap();
        assert_eq!(page.replies.len(), 2);
        assert!(page.replies[0].emote_map().is_empty());
        let map = page.replies[1].emote_map();
        assert_eq!(map.get("[doge]").map(String::as_str), Some(""));
        assert_eq!(
            map.get("[笑哭]").map(String::as_str),
            Some("https://i0.hdslb.com/bfs/emote/x.png")
        );
        assert_eq!(
            map.get("[别名_笑哭]").map(String::as_str),
            Some("https://i0.hdslb.com/bfs/emote/x.png")
        );
        assert!(!map.contains_key("[异常]"));
    }

    #[test]
    fn test_detect_comment_image_format_and_sanitize_filename() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let jpg = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let gif87 = b"GIF87a\x01\x00\x01\x00";
        let gif89 = b"GIF89a\x01\x00\x01\x00";
        let webp = b"RIFF\x12\x00\x00\x00WEBPVP8 ";

        assert_eq!(
            detect_comment_image_format(png),
            Some(ImageFormat {
                mime: "image/png",
                ext: "png",
            })
        );
        assert_eq!(
            detect_comment_image_format(jpg),
            Some(ImageFormat {
                mime: "image/jpeg",
                ext: "jpg",
            })
        );
        assert_eq!(
            detect_comment_image_format(gif87),
            Some(ImageFormat {
                mime: "image/gif",
                ext: "gif",
            })
        );
        assert_eq!(
            detect_comment_image_format(gif89),
            Some(ImageFormat {
                mime: "image/gif",
                ext: "gif",
            })
        );
        assert_eq!(
            detect_comment_image_format(webp),
            Some(ImageFormat {
                mime: "image/webp",
                ext: "webp",
            })
        );
        assert_eq!(detect_comment_image_format(b"hello world"), None);
        assert_eq!(detect_comment_image_format(b"RIFF1234"), None);
        assert_eq!(detect_comment_image_format(b""), None);

        assert_eq!(
            sanitize_upload_filename(Path::new("shot\"bad;\r\n.png"), "png"),
            "shotbad.png"
        );
        assert_eq!(
            sanitize_upload_filename(Path::new("\";\n"), "jpg"),
            "image.jpg"
        );
    }

    #[test]
    fn test_validate_comment_images_guards() {
        let dir = tempfile::tempdir().unwrap();
        let valid_png = dir.path().join("ok.png");
        std::fs::write(&valid_png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        let valid_gif = dir.path().join("ok.gif");
        std::fs::write(&valid_gif, b"GIF89a\x01\x00\x01\x00").unwrap();
        let empty = dir.path().join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        let fake_png = dir.path().join("fake.png");
        std::fs::write(&fake_png, b"not actually a png").unwrap();
        let missing = dir.path().join("missing.jpg");

        assert!(validate_comment_images(&[valid_png.clone(), valid_gif.clone()]).is_ok());
        assert!(matches!(
            validate_comment_images(&[missing]).unwrap_err(),
            BiliLiveError::Input(_)
        ));
        assert!(matches!(
            validate_comment_images(&[dir.path().to_path_buf()]).unwrap_err(),
            BiliLiveError::Input(_)
        ));
        assert!(matches!(
            validate_comment_images(&[empty]).unwrap_err(),
            BiliLiveError::Input(_)
        ));
        assert!(matches!(
            validate_comment_images(&[fake_png]).unwrap_err(),
            BiliLiveError::Input(_)
        ));

        let too_many: Vec<PathBuf> = (0..=MAX_COMMENT_IMAGES)
            .map(|_| valid_png.clone())
            .collect();
        assert!(matches!(
            validate_comment_images(&too_many).unwrap_err(),
            BiliLiveError::Input(_)
        ));
    }

    #[test]
    fn test_build_bfs_upload_multipart_body() {
        let payload = b"\x89PNG\r\n\x1a\nTESTBYTES";
        let body = build_bfs_upload_multipart_body(
            "test-boundary",
            "csrf_123",
            "demo.png",
            "image/png",
            payload,
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(
            "--test-boundary\r\nContent-Disposition: form-data; name=\"biz\"\r\n\r\nnew_dyn\r\n"
        ));
        assert!(text.contains(
            "--test-boundary\r\nContent-Disposition: form-data; name=\"category\"\r\n\r\ndaily\r\n"
        ));
        assert!(text.contains(
            "--test-boundary\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\ncsrf_123\r\n"
        ));
        assert!(text.contains(
            "Content-Disposition: form-data; name=\"file_up\"; filename=\"demo.png\"\r\nContent-Type: image/png\r\n\r\n"
        ));
        assert!(body.windows(payload.len()).any(|w| w == payload));
        assert!(text.ends_with("\r\n--test-boundary--\r\n"));
    }

    #[test]
    fn test_upload_comment_image_and_post_with_pictures_http_mock() {
        use std::io::{BufRead, BufReader, Read as _, Write};
        use std::net::TcpListener;

        let _lock = crate::api::client::TEST_ENV_MUTEX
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
        let img_path = dir.path().join("sample.png");
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x01\x02\x03";
        std::fs::write(&img_path, png_bytes).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        unsafe {
            std::env::set_var("BT_API_BASE_URL", format!("http://127.0.0.1:{port}"));
        }

        let handle = std::thread::spawn(move || {
            for idx in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut content_len = 0usize;
                let mut content_type = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("content-type:") {
                        content_type = line.split_once(':').unwrap().1.trim().to_string();
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body).unwrap();
                }

                let resp_body = match idx {
                    0 => {
                        assert!(first.starts_with("POST /x/dynamic/feed/draw/upload_bfs "));
                        assert!(content_type.starts_with("multipart/form-data; boundary="));
                        let body_text = String::from_utf8_lossy(&body);
                        assert!(body_text.contains("name=\"biz\"\r\n\r\nnew_dyn"));
                        assert!(body_text.contains("name=\"category\"\r\n\r\ndaily"));
                        assert!(body_text.contains("name=\"csrf\"\r\n\r\ncsrf_tok"));
                        assert!(body_text.contains("filename=\"sample.png\""));
                        assert!(body_text.contains("Content-Type: image/png"));
                        assert!(body.windows(png_bytes.len()).any(|w| w == png_bytes));
                        r#"{"code":0,"message":"0","data":{"image_url":"https://i0.hdslb.com/bfs/new_dyn/demo.png","image_width":640,"image_height":480,"img_size":12.5}}"#
                    }
                    1 => {
                        assert!(first.starts_with("POST /x/v2/reply/add "));
                        let form: HashMap<String, String> =
                            url::form_urlencoded::parse(&body).into_owned().collect();
                        assert_eq!(form.get("oid").map(String::as_str), Some("79677524"));
                        assert_eq!(form.get("message").map(String::as_str), Some("带图评论"));
                        assert_eq!(form.get("csrf").map(String::as_str), Some("csrf_tok"));
                        let pics: Vec<UploadedCommentPicture> =
                            serde_json::from_str(form.get("pictures").unwrap()).unwrap();
                        assert_eq!(pics.len(), 1);
                        assert_eq!(pics[0].img_src, "https://i0.hdslb.com/bfs/new_dyn/demo.png");
                        assert_eq!(pics[0].img_width, 640);
                        assert_eq!(pics[0].img_height, 480);
                        assert!((pics[0].img_size - 12.5).abs() < f64::EPSILON);
                        r#"{"code":0,"message":"0","data":{"rpid":12345}}"#
                    }
                    2 => r#"{"code":-101,"message":"账号未登录"}"#,
                    3 => r#"{"code":12002,"message":"风控拦截"}"#,
                    _ => r#"{"code":0,"message":"0","data":{}}"#,
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let cookies = test_cookies();
        let pic = upload_comment_image(&cookies, &img_path).unwrap();
        assert_eq!(pic.img_src, "https://i0.hdslb.com/bfs/new_dyn/demo.png");
        assert_eq!(pic.img_width, 640);
        assert_eq!(pic.img_height, 480);
        assert!((pic.img_size - 12.5).abs() < f64::EPSILON);

        let posted = post_comment_with_pictures(
            &cookies,
            79677524,
            "带图评论",
            None,
            None,
            std::slice::from_ref(&pic),
        )
        .unwrap();
        assert_eq!(posted["rpid"], 12345);

        assert!(matches!(
            upload_comment_image(&cookies, &img_path).unwrap_err(),
            BiliLiveError::Auth(_)
        ));
        assert!(matches!(
            upload_comment_image(&cookies, &img_path).unwrap_err(),
            BiliLiveError::Api(_)
        ));
        assert!(matches!(
            upload_comment_image(&cookies, &img_path).unwrap_err(),
            BiliLiveError::Parse(_)
        ));

        let too_many = vec![pic; MAX_COMMENT_IMAGES + 1];
        assert!(matches!(
            post_comment_with_pictures(&cookies, 79677524, "too many", None, None, &too_many)
                .unwrap_err(),
            BiliLiveError::Input(_)
        ));

        handle.join().unwrap();
    }
}
