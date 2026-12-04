use crate::api::live::LiveDanmakuReply;
use crate::auth::cookies::Cookies;
use crate::cli::output::{is_json, is_quiet};
use crate::error::{BiliLiveError, Result};
use crate::live::ws::{InteractKind, LiveEvent, now_hhmmss, spawn_live_ws_listener};
use crate::ui::components::{slice_input_window, truncate_ansi_to_width, wrap_to_width};
use crate::ui::emote::{
    EmoteRenderer, KITTY_DELETE_ALL, ResolvedSegment, SYNC_OUTPUT_BEGIN, SYNC_OUTPUT_END,
    render_segments_line, segments_display_width, wrap_resolved_segments,
};
use crate::ui::theme::{BILI_CYAN, BILI_PINK, color_enabled, terminal_width};
use crate::utils::string::{display_width, pad_to_width, truncate_to_width};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::style::{Color, Stylize};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{execute, queue};
use std::collections::{HashMap, VecDeque};
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_CHAT_ITEMS: usize = 800;
const MAX_MENTION_USERS: usize = 300;
const MAX_PICKER_ROWS: usize = 6;
const MAX_INPUT_HISTORY: usize = 100;
const DANMAKU_CHAR_LIMIT: usize = 30;

/// RAII 守卫：无论正常退出还是异常中断，自动退出备用屏幕并恢复终端光标与 Cooked 模式
struct TerminalGuard {
    kb_enhanced: bool,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().map_err(BiliLiveError::Io)?;
        let mut stdout = std::io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, Clear(ClearType::All), Show) {
            let _ = disable_raw_mode();
            return Err(BiliLiveError::Io(err));
        }
        crate::utils::interrupt::set_alt_screen_active(true);
        let kb_enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
            && execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok();
        if kb_enhanced {
            crate::utils::interrupt::set_kb_enhancement_active(true);
        }
        Ok(Self { kb_enhanced })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout();
        if self.kb_enhanced {
            let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(stdout, Show, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        crate::utils::interrupt::set_kb_enhancement_active(false);
        crate::utils::interrupt::set_alt_screen_active(false);
    }
}

fn is_ctrl_char(code: KeyCode, modifiers: KeyModifiers, target: char) -> bool {
    modifiers.contains(KeyModifiers::CONTROL)
        && !modifiers.contains(KeyModifiers::ALT)
        && matches!(code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&target))
}

fn is_alt_char(code: KeyCode, modifiers: KeyModifiers, target: char) -> bool {
    modifiers.contains(KeyModifiers::ALT)
        && !modifiers.contains(KeyModifiers::CONTROL)
        && matches!(code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&target))
}

fn is_alt_less(code: KeyCode, modifiers: KeyModifiers) -> bool {
    if !modifiers.contains(KeyModifiers::ALT) || modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    match code {
        KeyCode::Char('<') => true,
        // Kitty/Ghostty/WezTerm/Foot/Alacritty 在 DISAMBIGUATE_ESCAPE_CODES 下上报未换档键码
        KeyCode::Char(',') => modifiers.contains(KeyModifiers::SHIFT),
        _ => false,
    }
}

fn is_alt_greater(code: KeyCode, modifiers: KeyModifiers) -> bool {
    if !modifiers.contains(KeyModifiers::ALT) || modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    match code {
        KeyCode::Char('>') => true,
        // Kitty/Ghostty/WezTerm/Foot/Alacritty 在 DISAMBIGUATE_ESCAPE_CODES 下上报未换档键码
        KeyCode::Char('.') => modifiers.contains(KeyModifiers::SHIFT),
        _ => false,
    }
}

fn is_help_shortcut(code: KeyCode, modifiers: KeyModifiers) -> bool {
    if !modifiers.contains(KeyModifiers::CONTROL) || modifiers.contains(KeyModifiers::ALT) {
        return false;
    }
    match code {
        // 支持 Kitty/CSI-u 协议下的 Ctrl+Shift+? / Ctrl+? / Ctrl+/
        KeyCode::Char('?' | '/') => true,
        // 兼容传统终端：Ctrl+/ (0x1F) 会被 crossterm 解析为 Ctrl+7 或 Ctrl+_
        KeyCode::Char('7' | '_') => true,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct HistoryDanmaku {
    pub time: String,
    pub uid: i64,
    pub uname: String,
    pub text: String,
    pub emotes: HashMap<String, String>,
    pub sticker_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RoomInitialContext {
    pub room_id: i64,
    pub title: String,
    pub area_name: String,
    pub anchor_uid: i64,
    pub anchor_name: String,
    pub is_live: bool,
    pub online: u64,
    pub history_items: Vec<HistoryDanmaku>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MentionPriority {
    Enter = 0,
    Active = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MentionCandidate {
    uid: i64,
    uname: String,
    priority: MentionPriority,
    tag: &'static str,
    is_anchor: bool,
    last_dmid: Option<String>,
    last_seq: u64,
}

#[derive(Debug, Default)]
struct MentionDirectory {
    entries: Vec<MentionCandidate>,
    seq: u64,
    anchor_uid: i64,
    self_uid: i64,
}

impl MentionDirectory {
    fn new(anchor_uid: i64, self_uid: i64) -> Self {
        Self {
            entries: Vec::new(),
            seq: 0,
            anchor_uid,
            self_uid,
        }
    }

    fn set_self_uid(&mut self, uid: i64) {
        if uid > 0 {
            self.self_uid = uid;
            self.entries.retain(|e| e.uid != uid);
        }
    }

    fn record(
        &mut self,
        uid: i64,
        uname: &str,
        priority: MentionPriority,
        tag: &'static str,
        dmid: Option<String>,
    ) {
        let clean_name = uname.trim();
        if clean_name.is_empty() || (uid == 0 && clean_name == "观众") {
            return;
        }
        if self.self_uid > 0 && uid == self.self_uid {
            return;
        }

        let is_anchor = tag == "主播" || (self.anchor_uid > 0 && uid == self.anchor_uid);
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;

        let existing_idx = self.entries.iter().position(|e| {
            (uid > 0 && e.uid == uid)
                || ((uid == 0 || e.uid == 0) && e.uname.eq_ignore_ascii_case(clean_name))
        });

        if let Some(idx) = existing_idx {
            let entry = &mut self.entries[idx];
            if entry.uid == 0 && uid > 0 {
                entry.uid = uid;
            }
            if !clean_name.contains('*') || entry.uname.contains('*') {
                entry.uname = clean_name.to_string();
            }
            if is_anchor {
                entry.is_anchor = true;
                entry.tag = "主播";
            }
            if priority >= entry.priority {
                entry.priority = priority;
                if !entry.is_anchor {
                    entry.tag = tag;
                }
                entry.last_seq = seq;
            }
            if dmid.is_some() {
                entry.last_dmid = dmid;
            }
            return;
        }

        self.entries.push(MentionCandidate {
            uid,
            uname: clean_name.to_string(),
            priority,
            tag: if is_anchor { "主播" } else { tag },
            is_anchor,
            last_dmid: dmid,
            last_seq: seq,
        });

        if self.entries.len() > MAX_MENTION_USERS
            && let Some((evict_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| (c.is_anchor, c.priority, c.last_seq))
        {
            self.entries.remove(evict_idx);
        }
    }

    fn query(&self, keyword: &str) -> Vec<MentionCandidate> {
        let q = keyword.to_lowercase();
        let numeric_q = !q.is_empty() && q.chars().all(|c| c.is_ascii_digit());
        let mut matched: Vec<MentionCandidate> = self
            .entries
            .iter()
            .filter(|c| {
                if q.is_empty() {
                    return true;
                }
                c.uname.to_lowercase().contains(&q)
                    || (numeric_q && c.uid > 0 && c.uid.to_string().contains(&q))
            })
            .cloned()
            .collect();

        matched.sort_by(|a, b| {
            let a_prefix = !q.is_empty() && a.uname.to_lowercase().starts_with(&q);
            let b_prefix = !q.is_empty() && b.uname.to_lowercase().starts_with(&q);
            b_prefix
                .cmp(&a_prefix)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| b.last_seq.cmp(&a.last_seq))
        });
        matched
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplyTarget {
    uid: i64,
    uname: String,
    dmid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MentionPicker {
    at_idx: usize,
    selected: usize,
}

fn picker_query(input_chars: &[char], cursor_idx: usize, picker: &MentionPicker) -> Option<String> {
    if picker.at_idx < input_chars.len()
        && input_chars[picker.at_idx] == '@'
        && cursor_idx > picker.at_idx
        && cursor_idx <= input_chars.len()
    {
        let slice = &input_chars[picker.at_idx + 1..cursor_idx];
        // `@` 后紧跟空白（如 "@ "）视为普通文本输入，立即关闭候选浮层
        if slice.first().is_some_and(|ch| ch.is_whitespace()) {
            return None;
        }
        Some(slice.iter().collect())
    } else {
        None
    }
}

fn sync_mention_picker(
    picker: &mut Option<MentionPicker>,
    input_chars: &[char],
    cursor_idx: usize,
    directory: &MentionDirectory,
) -> (String, Vec<MentionCandidate>) {
    let Some(p) = picker.as_mut() else {
        return (String::new(), Vec::new());
    };
    let Some(query) = picker_query(input_chars, cursor_idx, p) else {
        *picker = None;
        return (String::new(), Vec::new());
    };
    let candidates = directory.query(&query);
    if candidates.is_empty() {
        // 查询包含空白且无任何匹配（如 "@Alice hello"）时自动关闭浮层，避免卡在"暂无匹配观众"
        if query.chars().any(char::is_whitespace) {
            *picker = None;
            return (String::new(), Vec::new());
        }
        p.selected = 0;
    } else if p.selected >= candidates.len() {
        p.selected = candidates.len() - 1;
    }
    (query, candidates)
}

fn accept_mention_candidate(
    candidate: &MentionCandidate,
    picker: &mut Option<MentionPicker>,
    reply_target: &mut Option<ReplyTarget>,
    input_chars: &mut Vec<char>,
    cursor_idx: &mut usize,
) {
    let Some(p) = picker.take() else {
        return;
    };
    if p.at_idx < input_chars.len() && *cursor_idx >= p.at_idx && *cursor_idx <= input_chars.len() {
        input_chars.drain(p.at_idx..*cursor_idx);
        *cursor_idx = p.at_idx;
    }
    if candidate.uid > 0 {
        *reply_target = Some(ReplyTarget {
            uid: candidate.uid,
            uname: candidate.uname.clone(),
            dmid: candidate.last_dmid.clone(),
        });
    } else {
        // 切换至无 UID 兜底用户时必须清空旧原生回复目标，避免误发旧用户的 reply_mid
        *reply_target = None;
        let fallback: Vec<char> = format!("@{} ", candidate.uname).chars().collect();
        let ins_len = fallback.len();
        input_chars.splice(*cursor_idx..*cursor_idx, fallback);
        *cursor_idx += ins_len;
    }
}

/// 处理 `@` 浮层打开时的 Enter：有匹配则采纳选中项，0 匹配则仅关闭浮层而不立即发送残缺文本
fn handle_mention_picker_enter(
    picker: &mut Option<MentionPicker>,
    reply_target: &mut Option<ReplyTarget>,
    input_chars: &mut Vec<char>,
    cursor_idx: &mut usize,
    directory: &MentionDirectory,
    input_history: &mut InputHistory,
) -> bool {
    if picker.is_none() {
        return false;
    }
    let (_, cands) = sync_mention_picker(picker, input_chars, *cursor_idx, directory);
    if let Some(sel) = picker.as_ref().and_then(|p| cands.get(p.selected)) {
        accept_mention_candidate(sel, picker, reply_target, input_chars, cursor_idx);
        input_history.reset_nav();
    } else {
        *picker = None;
    }
    true
}

fn should_open_mention_picker(input_chars: &[char], inserted_at_idx: usize) -> bool {
    inserted_at_idx == 0
        || input_chars
            .get(inserted_at_idx.saturating_sub(1))
            .is_some_and(|ch| ch.is_whitespace())
}

#[derive(Debug, Default)]
struct InputHistory {
    entries: VecDeque<String>,
    cursor: Option<usize>,
    draft: String,
}

impl InputHistory {
    fn push(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.back().is_none_or(|last| last != trimmed) {
            if self.entries.len() >= MAX_INPUT_HISTORY {
                self.entries.pop_front();
            }
            self.entries.push_back(trimmed.to_string());
        }
        self.reset_nav();
    }

    fn reset_nav(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    fn prev(&mut self, input_chars: &mut Vec<char>, cursor_idx: &mut usize) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let next_idx = match self.cursor {
            None => {
                self.draft = input_chars.iter().collect();
                self.entries.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.cursor = Some(next_idx);
        *input_chars = self.entries[next_idx].chars().collect();
        *cursor_idx = input_chars.len();
        true
    }

    fn next(&mut self, input_chars: &mut Vec<char>, cursor_idx: &mut usize) -> bool {
        let Some(idx) = self.cursor else {
            return false;
        };
        if idx + 1 < self.entries.len() {
            let next_idx = idx + 1;
            self.cursor = Some(next_idx);
            *input_chars = self.entries[next_idx].chars().collect();
            *cursor_idx = input_chars.len();
        } else {
            self.cursor = None;
            let draft = std::mem::take(&mut self.draft);
            *input_chars = draft.chars().collect();
            *cursor_idx = input_chars.len();
        }
        true
    }
}

#[derive(Debug, Clone)]
enum FeedItemKind {
    Danmaku {
        uid: i64,
        uname: String,
        text: String,
        medal: Option<(String, u32)>,
        guard_level: u8,
        is_admin: bool,
        is_self: bool,
        color_rgb: u32,
        dmid: Option<String>,
        reply_mid: Option<i64>,
        reply_uname: Option<String>,
        mentions_self: bool,
        emotes: HashMap<String, String>,
        sticker_url: Option<String>,
    },
    SuperChat {
        uid: i64,
        uname: String,
        price: i64,
        text: String,
    },
    Gift {
        uid: i64,
        uname: String,
        action: String,
        gift_name: String,
        num: u64,
    },
    GuardBuy {
        uid: i64,
        uname: String,
        guard_name: String,
        num: u64,
    },
    Interact {
        uid: i64,
        uname: String,
        kind: InteractKind,
        medal: Option<(String, u32)>,
    },
    System {
        is_error: bool,
        message: String,
    },
}

#[derive(Debug, Clone)]
struct FeedItem {
    id: u64,
    time: String,
    kind: FeedItemKind,
}

impl FeedItem {
    fn is_enter_event(&self) -> bool {
        matches!(
            self.kind,
            FeedItemKind::Interact {
                kind: InteractKind::Enter,
                ..
            }
        )
    }

    fn is_visible(&self, show_enter: bool) -> bool {
        show_enter || !self.is_enter_event()
    }

    fn reply_info(&self, self_uid: i64) -> Option<ReplyTarget> {
        match &self.kind {
            FeedItemKind::Danmaku {
                uid,
                uname,
                is_self,
                dmid,
                ..
            } => {
                if *is_self || (self_uid > 0 && *uid == self_uid) {
                    return None;
                }
                let clean = uname.trim();
                if clean.is_empty() || (*uid == 0 && clean == "观众") {
                    return None;
                }
                Some(ReplyTarget {
                    uid: *uid,
                    uname: clean.to_string(),
                    dmid: dmid.clone(),
                })
            }
            FeedItemKind::SuperChat { uid, uname, .. }
            | FeedItemKind::Gift { uid, uname, .. }
            | FeedItemKind::GuardBuy { uid, uname, .. }
            | FeedItemKind::Interact { uid, uname, .. } => {
                if self_uid > 0 && *uid == self_uid {
                    return None;
                }
                let clean = uname.trim();
                if clean.is_empty() || (*uid == 0 && clean == "观众") {
                    return None;
                }
                Some(ReplyTarget {
                    uid: *uid,
                    uname: clean.to_string(),
                    dmid: None,
                })
            }
            FeedItemKind::System { .. } => None,
        }
    }
}

fn step_feed_selection(
    feed: &VecDeque<FeedItem>,
    selected_id: &mut Option<u64>,
    move_older: bool,
    show_enter: bool,
    self_uid: i64,
    visible_id_range: Option<(u64, u64)>,
) -> Option<ReplyTarget> {
    let selectable: Vec<&FeedItem> = feed
        .iter()
        .filter(|item| item.is_visible(show_enter) && item.reply_info(self_uid).is_some())
        .collect();
    if selectable.is_empty() {
        *selected_id = None;
        return None;
    }

    let cur_pos = selected_id.and_then(|id| selectable.iter().position(|item| item.id == id));
    let next_pos = match cur_pos {
        Some(idx) => {
            if move_older {
                Some(idx.saturating_sub(1))
            } else if idx + 1 < selectable.len() {
                Some(idx + 1)
            } else {
                None // 已在最新一条，继续向下则退出选中状态
            }
        }
        None => {
            if let Some((vis_first, vis_last)) = visible_id_range {
                // 用户已向上回看时，从当前视口内的可见评论起选，而非直接跳回底部最新一条
                if move_older {
                    selectable
                        .iter()
                        .rposition(|item| item.id >= vis_first && item.id <= vis_last)
                        .or_else(|| selectable.iter().rposition(|item| item.id < vis_first))
                        .or_else(|| selectable.iter().position(|item| item.id > vis_last))
                } else {
                    selectable
                        .iter()
                        .position(|item| item.id >= vis_first && item.id <= vis_last)
                        .or_else(|| selectable.iter().position(|item| item.id > vis_last))
                }
            } else if move_older {
                Some(selectable.len() - 1)
            } else {
                None
            }
        }
    };

    *selected_id = next_pos.map(|idx| selectable[idx].id);
    next_pos.and_then(|idx| selectable[idx].reply_info(self_uid))
}

fn backward_word_idx(chars: &[char], mut idx: usize) -> usize {
    while idx > 0 && chars[idx - 1].is_whitespace() {
        idx -= 1;
    }
    while idx > 0 && !chars[idx - 1].is_whitespace() {
        idx -= 1;
    }
    idx
}

fn forward_word_idx(chars: &[char], mut idx: usize) -> usize {
    let len = chars.len();
    while idx < len && chars[idx].is_whitespace() {
        idx += 1;
    }
    while idx < len && !chars[idx].is_whitespace() {
        idx += 1;
    }
    idx
}

fn kill_word_forward(chars: &mut Vec<char>, cursor_idx: usize) -> bool {
    let end = forward_word_idx(chars, cursor_idx);
    if end > cursor_idx {
        chars.drain(cursor_idx..end);
        true
    } else {
        false
    }
}

fn apply_reply_target(
    target: ReplyTarget,
    reply_target: &mut Option<ReplyTarget>,
    input_chars: &mut Vec<char>,
    cursor_idx: &mut usize,
) {
    if target.uid > 0 {
        *reply_target = Some(target);
    } else {
        // 切换至无 UID 兜底用户时必须清空旧原生回复目标，避免误发旧用户的 reply_mid
        *reply_target = None;
        let prefix = format!("@{} ", target.uname);
        let current: String = input_chars.iter().collect();
        if !current.starts_with(&prefix) {
            let prefix_chars: Vec<char> = prefix.chars().collect();
            let add_len = prefix_chars.len();
            input_chars.splice(0..0, prefix_chars);
            *cursor_idx += add_len;
        }
    }
}

const SELF_ECHO_TTL: Duration = Duration::from_secs(8);
const INFLIGHT_SELF_ECHO_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
struct PendingSelfEcho {
    send_id: u64,
    text: String,
    updated_at: Instant,
    ws_seen: bool,
    http_done: bool,
    local_feed_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsSelfEchoDecision {
    /// WS 广播尚未被本地回显覆盖，应直接插入展示
    Display,
    /// 已被本地回显覆盖，跳过重复插入；携带对应本地条目 ID 供精确回填表情与贴纸
    SkipLocalEcho { local_feed_id: Option<u64> },
}

/// 协调本地弹幕回显与 WebSocket `is_self` 广播的竞态，无论 HTTP 先返回还是 WS 先到达都只显示一次
#[derive(Debug, Default)]
struct SelfEchoTracker {
    entries: VecDeque<PendingSelfEcho>,
}

impl SelfEchoTracker {
    fn purge_expired(&mut self, now: Instant) {
        self.entries.retain(|e| {
            let ttl = if e.http_done {
                SELF_ECHO_TTL
            } else {
                INFLIGHT_SELF_ECHO_TTL
            };
            now.saturating_duration_since(e.updated_at) < ttl
        });
    }

    fn on_send_start(&mut self, send_id: u64, text: String, now: Instant) {
        self.purge_expired(now);
        self.entries.push_back(PendingSelfEcho {
            send_id,
            text,
            updated_at: now,
            ws_seen: false,
            http_done: false,
            local_feed_id: None,
        });
    }

    /// HTTP 发送成功回执：返回 true 表示需要插入本地回显，false 表示 WS 广播已先展示过
    fn on_http_done(&mut self, send_id: u64, now: Instant) -> bool {
        self.purge_expired(now);
        if let Some(pos) = self.entries.iter().position(|e| e.send_id == send_id) {
            if self.entries[pos].ws_seen {
                self.entries.remove(pos);
                return false;
            }
            self.entries[pos].http_done = true;
            self.entries[pos].updated_at = now;
            return true;
        }
        true
    }

    /// 将本地回显插入 `feed` 后分配的唯一 `feed_id` 绑定到对应 `send_id`，
    /// 确保稍后 WS `is_self` 广播去重时严格按 FIFO 回填到对应的本地回显条目。
    fn bind_local_feed_id(&mut self, send_id: u64, feed_id: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.send_id == send_id) {
            entry.local_feed_id = Some(feed_id);
        }
    }

    fn on_http_err(&mut self, send_id: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.send_id == send_id)
            && let Some(removed) = self.entries.remove(pos)
            && removed.ws_seen
        {
            // 失败的请求不可能产生服务端广播，将已记录的 ws_seen 归还给同文案的其余在途请求
            if let Some(done_pos) = self
                .entries
                .iter()
                .position(|e| e.text == removed.text && e.http_done && !e.ws_seen)
            {
                self.entries.remove(done_pos);
            } else if let Some(sibling) = self
                .entries
                .iter_mut()
                .find(|e| e.text == removed.text && !e.ws_seen)
            {
                sibling.ws_seen = true;
                sibling.updated_at = removed.updated_at;
            }
        }
    }

    /// 收到 WS `is_self` 广播：返回 `Display` 表示正常展示，返回 `SkipLocalEcho` 表示已被本地回显覆盖
    fn on_ws_self_danmaku_decision(&mut self, text: &str, now: Instant) -> WsSelfEchoDecision {
        self.purge_expired(now);
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.text == text && e.http_done && !e.ws_seen)
        {
            let removed = self.entries.remove(pos);
            return WsSelfEchoDecision::SkipLocalEcho {
                local_feed_id: removed.and_then(|e| e.local_feed_id),
            };
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.text == text && !e.ws_seen)
        {
            self.entries[pos].ws_seen = true;
            self.entries[pos].updated_at = now;
            return WsSelfEchoDecision::Display;
        }
        WsSelfEchoDecision::Display
    }

    #[cfg(test)]
    fn on_ws_self_danmaku(&mut self, text: &str, now: Instant) -> bool {
        matches!(
            self.on_ws_self_danmaku_decision(text, now),
            WsSelfEchoDecision::Display
        )
    }
}

enum UiMsg {
    Live(LiveEvent),
    SendDone {
        send_id: u64,
        text: String,
        reply_mid: Option<i64>,
        reply_uname: Option<String>,
    },
    SendErr {
        send_id: u64,
        err: String,
    },
    EmoteReady,
}

/// 流式监听模式 (`bit live danmaku [ROOM] -f`)：持续输出弹幕流或 NDJSON 事件流
pub fn run_follow_stream(
    ctx: RoomInitialContext,
    cookies: Option<Cookies>,
    show_enter: bool,
    max_events: Option<u32>,
) -> Result<()> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<LiveEvent>();
    let _ws_handle = spawn_live_ws_listener(ctx.room_id, cookies, stop_flag.clone(), tx);

    if !is_json() && !is_quiet() {
        let use_color = color_enabled();
        let mut stderr = std::io::stderr();
        if use_color {
            let _ = writeln!(
                stderr,
                "  {} 正在实时监听直播间 {} ({}) · 按 Ctrl+C 停止",
                "●".with(BILI_PINK).bold(),
                format!("#{}", ctx.room_id).with(BILI_CYAN).bold(),
                ctx.title
            );
        } else {
            let _ = writeln!(
                stderr,
                "  ● 正在实时监听直播间 #{} ({}) · 按 Ctrl+C 停止",
                ctx.room_id, ctx.title
            );
        }
    }

    let use_color = color_enabled();
    let emote_renderer = EmoteRenderer::from_runtime();
    let mut emitted: u32 = 0;
    loop {
        if crate::utils::interrupt::is_interrupted() {
            stop_flag.store(true, Ordering::Relaxed);
            return Err(BiliLiveError::Interrupted);
        }
        match rx.recv_timeout(Duration::from_millis(120)) {
            Ok(ev) => {
                if let LiveEvent::Interact {
                    kind: InteractKind::Enter,
                    ..
                } = &ev
                    && !show_enter
                {
                    continue;
                }

                if is_json() {
                    // 仅输出用户可见的业务消息事件，过滤高频人气心跳避免刷屏（仍保留开下播状态变更）
                    if matches!(
                        ev,
                        LiveEvent::Danmaku { .. }
                            | LiveEvent::SuperChat { .. }
                            | LiveEvent::Gift { .. }
                            | LiveEvent::GuardBuy { .. }
                            | LiveEvent::Interact { .. }
                            | LiveEvent::RoomMeta { .. }
                    ) && let Ok(line) = serde_json::to_string(&ev)
                    {
                        let mut stdout = std::io::stdout().lock();
                        if writeln!(stdout, "{line}").is_err() {
                            stop_flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        emitted += 1;
                        if max_events.is_some_and(|lim| emitted >= lim) {
                            break;
                        }
                    }
                    continue;
                }

                if is_quiet() {
                    if let LiveEvent::Danmaku { uname, text, .. } = ev {
                        let mut stdout = std::io::stdout().lock();
                        if writeln!(stdout, "{uname}: {text}").is_err() {
                            stop_flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        emitted += 1;
                        if max_events.is_some_and(|lim| emitted >= lim) {
                            break;
                        }
                    }
                    continue;
                }

                if emote_renderer.is_active() {
                    match &ev {
                        LiveEvent::Danmaku {
                            text,
                            emotes,
                            sticker_url,
                            ..
                        } => {
                            emote_renderer.prefetch_page([(
                                text.as_str(),
                                emotes,
                                sticker_url.as_deref(),
                            )]);
                        }
                        LiveEvent::SuperChat { text, .. } => {
                            let empty = HashMap::new();
                            emote_renderer.prefetch_page([(text.as_str(), &empty, None)]);
                        }
                        _ => {}
                    }
                }

                if let Some(formatted) = format_follow_line_with_emotes(&ev, use_color, &emote_renderer) {
                    let mut stdout = std::io::stdout().lock();
                    if writeln!(stdout, "{formatted}").is_err() {
                        stop_flag.store(true, Ordering::Relaxed);
                        break;
                    }
                    if !matches!(ev, LiveEvent::Disconnected { .. }) {
                        emitted += 1;
                        if max_events.is_some_and(|lim| emitted >= lim) {
                            break;
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    Ok(())
}

fn format_reply_tag(reply_mid: Option<i64>, reply_uname: Option<&str>, text: &str) -> Option<String> {
    let target = match reply_uname.filter(|s| !s.is_empty()) {
        Some(name) => name.to_string(),
        None => format!("UID:{}", reply_mid.filter(|&m| m > 0)?),
    };
    let tag = format!("@{target}");
    if text.starts_with(&tag) {
        None
    } else {
        Some(tag)
    }
}

fn render_follow_body_lines<F>(
    prefix: (&str, &str),
    resolved: &[ResolvedSegment],
    raw_text: &str,
    max_width: usize,
    use_color: bool,
    is_graphical: bool,
    mut style_text: F,
) -> String
where
    F: FnMut(&str) -> String,
{
    let (prefix_plain, prefix_styled) = prefix;
    let max_width = max_width.max(16);
    let prefix_w = display_width(prefix_plain);
    let body_w = segments_display_width(resolved);
    let has_ctrl_break = raw_text.contains(['\n', '\r', '\t']);

    if !has_ctrl_break && (!is_graphical || prefix_w + body_w <= max_width) {
        return render_segments_line(resolved, use_color, false, &mut style_text)
            .into_scrolling_line(prefix_styled);
    }

    let mut out_lines: Vec<String> = Vec::new();
    if prefix_w + 6 <= max_width {
        let body_avail = (max_width - prefix_w).max(2);
        let cont_indent = " ".repeat(prefix_w.min(max_width / 2));
        for (idx, seg_line) in wrap_resolved_segments(resolved, body_avail)
            .iter()
            .enumerate()
        {
            let rendered = render_segments_line(seg_line, use_color, false, &mut style_text);
            let pfx = if idx == 0 {
                prefix_styled
            } else {
                cont_indent.as_str()
            };
            out_lines.push(rendered.into_scrolling_line(pfx));
        }
    } else {
        out_lines.push(prefix_styled.trim_end().to_string());
        let body_avail = max_width.saturating_sub(4).max(2);
        for seg_line in wrap_resolved_segments(resolved, body_avail) {
            let rendered = render_segments_line(&seg_line, use_color, false, &mut style_text);
            out_lines.push(rendered.into_scrolling_line("    "));
        }
    }
    out_lines.join("\n")
}

fn format_follow_line_with_emotes(
    ev: &LiveEvent,
    use_color: bool,
    emote_renderer: &EmoteRenderer,
) -> Option<String> {
    format_follow_line_with_emotes_width(ev, use_color, emote_renderer, terminal_width())
}

fn format_follow_line_with_emotes_width(
    ev: &LiveEvent,
    use_color: bool,
    emote_renderer: &EmoteRenderer,
    max_width: usize,
) -> Option<String> {
    match ev {
        LiveEvent::Danmaku {
            time,
            uname,
            text,
            medal,
            guard_level,
            is_admin,
            reply_mid,
            reply_uname,
            emotes,
            sticker_url,
            ..
        } => {
            let badge = build_plain_badge(*guard_level, *is_admin, medal.as_ref());
            let reply_tag = format_reply_tag(*reply_mid, reply_uname.as_deref(), text);
            let reply_plain = reply_tag
                .as_deref()
                .map(|t| format!("{t} "))
                .unwrap_or_default();
            let prefix_plain = if badge.is_empty() {
                format!("  {time} {uname}: {reply_plain}")
            } else {
                format!("  {time} {badge} {uname}: {reply_plain}")
            };
            let prefix_styled = if use_color {
                let reply_part = reply_tag
                    .as_deref()
                    .map(|t| format!("{} ", t.with(BILI_CYAN)))
                    .unwrap_or_default();
                format!(
                    "  {} {}{} {reply_part}",
                    time.as_str().dark_grey(),
                    if badge.is_empty() {
                        String::new()
                    } else {
                        format!("{} ", badge.with(BILI_CYAN))
                    },
                    format!("{uname}:").bold(),
                )
            } else {
                prefix_plain.clone()
            };
            let resolved = emote_renderer.resolve_live_danmaku_segments(
                text,
                emotes,
                sticker_url.as_deref(),
                false,
            );
            Some(render_follow_body_lines(
                (&prefix_plain, &prefix_styled),
                &resolved,
                text,
                max_width,
                use_color,
                emote_renderer.is_graphical(),
                |s| s.to_string(),
            ))
        }
        LiveEvent::SuperChat {
            time,
            uname,
            price,
            text,
            ..
        } => {
            let prefix_plain = format!("  {time} [SC ¥{price}] {uname}: ");
            let prefix_styled = if use_color {
                format!(
                    "  {} {} {} ",
                    time.as_str().dark_grey(),
                    format!("[SC ¥{price}]").with(BILI_PINK).bold(),
                    format!("{uname}:").yellow().bold(),
                )
            } else {
                prefix_plain.clone()
            };
            let empty = HashMap::new();
            let resolved = emote_renderer.resolve_segments(text, &empty, false);
            Some(render_follow_body_lines(
                (&prefix_plain, &prefix_styled),
                &resolved,
                text,
                max_width,
                use_color,
                emote_renderer.is_graphical(),
                |s| {
                    if use_color {
                        s.yellow().to_string()
                    } else {
                        s.to_string()
                    }
                },
            ))
        }
        LiveEvent::Gift {
            time,
            uname,
            action,
            gift_name,
            num,
            ..
        } => {
            if use_color {
                Some(format!(
                    "  {} 🎁 {} {action} {} × {num}",
                    time.as_str().dark_grey(),
                    uname.as_str().with(BILI_PINK).bold(),
                    gift_name.as_str().yellow()
                ))
            } else {
                Some(format!("  {time} 🎁 {uname} {action} {gift_name} × {num}"))
            }
        }
        LiveEvent::GuardBuy {
            time,
            uname,
            guard_name,
            num,
            ..
        } => {
            if use_color {
                Some(format!(
                    "  {} ⚓ {} 开通了 {} × {num}",
                    time.as_str().dark_grey(),
                    uname.as_str().with(BILI_PINK).bold(),
                    guard_name.as_str().with(BILI_CYAN).bold()
                ))
            } else {
                Some(format!("  {time} ⚓ {uname} 开通了 {guard_name} × {num}"))
            }
        }
        LiveEvent::Interact {
            time, uname, kind, ..
        } => {
            let label = kind.label();
            if use_color {
                Some(format!(
                    "  {} · {} {label}",
                    time.as_str().dark_grey(),
                    uname.as_str().dark_grey()
                ))
            } else {
                Some(format!("  {time} · {uname} {label}"))
            }
        }
        LiveEvent::Disconnected { reason } => {
            if use_color {
                Some(format!("  {} {reason}", "⚠".yellow().bold()))
            } else {
                Some(format!("  ⚠ {reason}"))
            }
        }
        _ => None,
    }
}

/// 看发一体全屏终端聊天室 TUI (`bit live chat [ROOM]` / `bit live danmaku -i`)
pub fn run_live_chat_tui(
    ctx: RoomInitialContext,
    cookies: Option<Cookies>,
    mut show_enter: bool,
) -> Result<()> {
    if is_json() {
        return Err(BiliLiveError::Input(
            "交互式弹幕聊天室不支持 --json 模式；如需 JSON 弹幕流请使用 `bit --json live danmaku <ROOM> -f`"
                .to_string(),
        ));
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(BiliLiveError::Input(
            "交互式弹幕聊天室需要交互式终端 (TTY)；管道环境请使用 `bit live danmaku <ROOM> -f`"
                .to_string(),
        ));
    }

    let _guard = TerminalGuard::enter()?;
    let emote_renderer = EmoteRenderer::from_runtime();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let (ws_tx, ws_rx) = mpsc::channel::<LiveEvent>();
    let (ui_tx, ui_rx) = mpsc::channel::<UiMsg>();

    // 非阻塞后台表情预取工作线程：拉取未命中缓存的图片与兜底小黄脸索引，就绪后通知主循环重绘
    let emote_req_tx: Option<mpsc::Sender<(Vec<String>, Vec<String>)>> =
        if emote_renderer.is_active() {
            let (tx, rx) = mpsc::channel::<(Vec<String>, Vec<String>)>();
            let store = emote_renderer.store_handle();
            let notify_tx = ui_tx.clone();
            std::thread::spawn(move || {
                while let Ok((mut urls, unresolved)) = rx.recv() {
                    let mut changed = false;
                    if !unresolved.is_empty() && !store.is_fallback_loaded() {
                        changed |= store.ensure_fallback_index_loaded();
                    }
                    for tok in &unresolved {
                        if let Some(u) = store.lookup_fallback_url(tok, false) {
                            urls.push(u);
                        }
                    }
                    if store.protocol().is_graphical() && !urls.is_empty() {
                        changed |= store.prefetch_urls(urls.iter().map(String::as_str));
                    }
                    if changed && notify_tx.send(UiMsg::EmoteReady).is_err() {
                        break;
                    }
                }
            });
            Some(tx)
        } else {
            None
        };

    let queue_emote_prefetch = |text: &str,
                                emotes: &HashMap<String, String>,
                                sticker_url: Option<&str>| {
        if let Some(ref tx) = emote_req_tx {
            let (urls, unresolved) =
                emote_renderer.inspect_uncached_for_tui(text, emotes, sticker_url);
            if !urls.is_empty() || !unresolved.is_empty() {
                let _ = tx.send((urls, unresolved));
            }
        }
    };

    // 转发 WebSocket 事件到统一 UI 通道
    let bridge_tx = ui_tx.clone();
    std::thread::spawn(move || {
        while let Ok(ev) = ws_rx.recv() {
            if bridge_tx.send(UiMsg::Live(ev)).is_err() {
                break;
            }
        }
    });

    let _ws_handle = spawn_live_ws_listener(ctx.room_id, cookies.clone(), stop_flag.clone(), ws_tx);

    let mut self_uid = cookies
        .as_ref()
        .and_then(|c| c.dede_user_id.trim().parse::<i64>().ok())
        .filter(|&id| id > 0)
        .unwrap_or(0);
    let mut self_uname: Option<String> =
        if self_uid > 0 && self_uid == ctx.anchor_uid && !ctx.anchor_name.is_empty() {
            Some(ctx.anchor_name.clone())
        } else {
            None
        };

    let mut mention_dir = MentionDirectory::new(ctx.anchor_uid, self_uid);
    if !ctx.anchor_name.is_empty() {
        mention_dir.record(
            ctx.anchor_uid,
            &ctx.anchor_name,
            MentionPriority::Active,
            "主播",
            None,
        );
    }

    let mut next_feed_id: u64 = 1;
    let mut feed: VecDeque<FeedItem> = VecDeque::with_capacity(MAX_CHAT_ITEMS);
    let mut init_urls: Vec<String> = Vec::new();
    let mut init_unresolved: Vec<String> = Vec::new();
    for item in ctx.history_items {
        if emote_req_tx.is_some() {
            let (u, unres) = emote_renderer.inspect_uncached_for_tui(
                &item.text,
                &item.emotes,
                item.sticker_url.as_deref(),
            );
            init_urls.extend(u);
            init_unresolved.extend(unres);
        }
        mention_dir.record(
            item.uid,
            &item.uname,
            MentionPriority::Active,
            "弹幕",
            None,
        );
        let id = next_feed_id;
        next_feed_id += 1;
        feed.push_back(FeedItem {
            id,
            time: item.time,
            kind: FeedItemKind::Danmaku {
                uid: item.uid,
                uname: item.uname,
                text: item.text,
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: self_uid > 0 && item.uid == self_uid,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: item.emotes,
                sticker_url: item.sticker_url,
            },
        });
    }
    if let Some(ref tx) = emote_req_tx
        && (!init_urls.is_empty() || !init_unresolved.is_empty())
    {
        let _ = tx.send((init_urls, init_unresolved));
    }
    let init_id = next_feed_id;
    next_feed_id += 1;
    feed.push_back(FeedItem {
        id: init_id,
        time: now_hhmmss(),
        kind: FeedItemKind::System {
            is_error: false,
            message: format!("正在连接直播间 #{} 弹幕服务器...", ctx.room_id),
        },
    });

    let mut room_title = ctx.title;
    let mut area_name = ctx.area_name;
    let anchor_name = ctx.anchor_name;
    let mut is_live = ctx.is_live;
    let mut online = ctx.online;
    let mut watched = String::from("-");
    let mut likes: u64 = 0;
    let mut popularity: u32 = 0;
    let mut ws_connected = false;

    let can_send = cookies
        .as_ref()
        .is_some_and(|c| !c.sessdata.is_empty() && !c.bili_jct.is_empty());

    let mut input_chars: Vec<char> = Vec::new();
    let mut cursor_idx: usize = 0;
    let mut input_history = InputHistory::default();
    let mut mention_picker: Option<MentionPicker> = None;
    let mut reply_target: Option<ReplyTarget> = None;
    let mut selected_feed_id: Option<u64> = None;
    let mut show_help = false;
    let mut help_scroll: usize = 0;
    let mut scroll_offset: usize = 0; // 距底部的视觉行数偏移
    let mut unread_below: usize = 0;
    let mut visible_feed_id_range: Option<(u64, u64)> = None;
    let mut next_send_id: u64 = 1;
    let mut self_echo_tracker = SelfEchoTracker::default();
    let mut dirty = true;

    loop {
        if crate::utils::interrupt::is_interrupted() {
            stop_flag.store(true, Ordering::Relaxed);
            return Err(BiliLiveError::Interrupted);
        }

        // 1. 消费所有待处理的后台消息
        while let Ok(msg) = ui_rx.try_recv() {
            dirty = true;
            match msg {
                UiMsg::Live(ev) => match ev {
                    LiveEvent::Connected { .. } => {
                        ws_connected = true;
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            now_hhmmss(),
                            FeedItemKind::System {
                                is_error: false,
                                message: "实时弹幕流已连接".to_string(),
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::Disconnected { reason } => {
                        ws_connected = false;
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            now_hhmmss(),
                            FeedItemKind::System {
                                is_error: true,
                                message: reason,
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::Danmaku {
                        time,
                        uid,
                        uname,
                        text,
                        medal,
                        guard_level,
                        is_admin,
                        color_rgb,
                        is_self,
                        dmid,
                        reply_mid,
                        reply_uname,
                        emotes,
                        sticker_url,
                    } => {
                        if is_self {
                            if uid > 0 && self_uid == 0 {
                                self_uid = uid;
                                mention_dir.set_self_uid(uid);
                            }
                            let clean_self = uname.trim();
                            if !clean_self.is_empty() && clean_self != "观众" && clean_self != "我" {
                                self_uname = Some(clean_self.to_string());
                            }
                        } else {
                            mention_dir.record(
                                uid,
                                &uname,
                                MentionPriority::Active,
                                "弹幕",
                                dmid.clone(),
                            );
                        }
                        // 协调本地回显与 WS 广播竞态：若本地已回显则跳过重复，但回填服务端下发的房间专属表情/贴纸并触发预取
                        if is_self
                            && try_dedup_ws_self_danmaku(
                                &mut self_echo_tracker,
                                &mut feed,
                                &text,
                                &emotes,
                                sticker_url.as_deref(),
                                Instant::now(),
                                queue_emote_prefetch,
                            )
                        {
                            continue;
                        }
                        queue_emote_prefetch(&text, &emotes, sticker_url.as_deref());
                        let mentions_self =
                            !is_self && self_uid > 0 && reply_mid == Some(self_uid);
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            time,
                            FeedItemKind::Danmaku {
                                uid,
                                uname,
                                text,
                                medal,
                                guard_level,
                                is_admin,
                                is_self,
                                color_rgb,
                                dmid,
                                reply_mid,
                                reply_uname,
                                mentions_self,
                                emotes,
                                sticker_url,
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::SuperChat {
                        time,
                        uid,
                        uname,
                        price,
                        text,
                    } => {
                        let empty_emotes = HashMap::new();
                        queue_emote_prefetch(&text, &empty_emotes, None);
                        mention_dir.record(uid, &uname, MentionPriority::Active, "SC", None);
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            time,
                            FeedItemKind::SuperChat {
                                uid,
                                uname,
                                price,
                                text,
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::Gift {
                        time,
                        uid,
                        uname,
                        action,
                        gift_name,
                        num,
                    } => {
                        mention_dir.record(uid, &uname, MentionPriority::Active, "礼物", None);
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            time,
                            FeedItemKind::Gift {
                                uid,
                                uname,
                                action,
                                gift_name,
                                num,
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::GuardBuy {
                        time,
                        uid,
                        uname,
                        guard_name,
                        num,
                    } => {
                        mention_dir.record(uid, &uname, MentionPriority::Active, "上舰", None);
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            time,
                            FeedItemKind::GuardBuy {
                                uid,
                                uname,
                                guard_name,
                                num,
                            },
                            scroll_offset > 0,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::Interact {
                        time,
                        uid,
                        uname,
                        kind,
                        medal,
                    } => {
                        let (prio, tag) = match kind {
                            InteractKind::Enter => (MentionPriority::Enter, "进房"),
                            InteractKind::Follow => (MentionPriority::Active, "关注"),
                            InteractKind::Share => (MentionPriority::Active, "分享"),
                        };
                        mention_dir.record(uid, &uname, prio, tag, None);
                        let count_unread =
                            scroll_offset > 0 && (show_enter || kind != InteractKind::Enter);
                        push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            time,
                            FeedItemKind::Interact {
                                uid,
                                uname,
                                kind,
                                medal,
                            },
                            count_unread,
                            &mut unread_below,
                        );
                    }
                    LiveEvent::RoomStats {
                        online: o,
                        watched: w,
                        likes: l,
                        popularity: p,
                    } => {
                        if let Some(v) = o {
                            online = v;
                        }
                        if let Some(v) = w {
                            watched = v;
                        }
                        if let Some(v) = l {
                            likes = v;
                        }
                        if let Some(v) = p {
                            popularity = v;
                        }
                    }
                    LiveEvent::RoomMeta {
                        title,
                        area_name: area,
                        is_live: live_flag,
                    } => {
                        if let Some(t) = title {
                            room_title = t;
                        }
                        if let Some(a) = area {
                            area_name = a;
                        }
                        if let Some(flag) = live_flag {
                            is_live = flag;
                        }
                    }
                },
                UiMsg::SendDone {
                    send_id,
                    text,
                    reply_mid,
                    reply_uname,
                } => {
                    if self_echo_tracker.on_http_done(send_id, Instant::now()) {
                        let empty_emotes = HashMap::new();
                        queue_emote_prefetch(&text, &empty_emotes, None);
                        let local_feed_id = push_feed(
                            &mut feed,
                            &mut next_feed_id,
                            now_hhmmss(),
                            FeedItemKind::Danmaku {
                                uid: self_uid,
                                uname: self_uname.clone().unwrap_or_default(),
                                text,
                                medal: None,
                                guard_level: 0,
                                is_admin: false,
                                is_self: true,
                                color_rgb: 0xFFFFFF,
                                dmid: None,
                                reply_mid,
                                reply_uname,
                                mentions_self: false,
                                emotes: empty_emotes,
                                sticker_url: None,
                            },
                            false,
                            &mut unread_below,
                        );
                        self_echo_tracker.bind_local_feed_id(send_id, local_feed_id);
                    }
                    scroll_offset = 0;
                    unread_below = 0;
                }
                UiMsg::SendErr { send_id, err } => {
                    self_echo_tracker.on_http_err(send_id);
                    push_feed(
                        &mut feed,
                        &mut next_feed_id,
                        now_hhmmss(),
                        FeedItemKind::System {
                            is_error: true,
                            message: format!("弹幕发送失败: {err}"),
                        },
                        false,
                        &mut unread_below,
                    );
                    scroll_offset = 0;
                    unread_below = 0;
                }
                UiMsg::EmoteReady => {
                    // dirty 已在循环顶部置为 true，本轮结束自动重绘最新表情图
                }
            }
        }

        // 若选中的消息已被淘汰或被隐藏（如关闭进房提示），自动清除选中状态
        if let Some(sel_id) = selected_feed_id
            && !feed
                .iter()
                .any(|item| item.id == sel_id && item.is_visible(show_enter))
        {
            selected_feed_id = None;
        }

        // 2. 按需重绘整个界面
        if dirty {
            let (picker_query_str, picker_candidates) =
                sync_mention_picker(&mut mention_picker, &input_chars, cursor_idx, &mention_dir);
            let state = RenderState {
                room_id: ctx.room_id,
                room_title: &room_title,
                area_name: &area_name,
                anchor_name: &anchor_name,
                is_live,
                online,
                watched: &watched,
                likes,
                popularity,
                ws_connected,
                show_enter,
                can_send,
                feed: &feed,
                input_chars: &input_chars,
                cursor_idx,
                reply_target: reply_target.as_ref(),
                selected_feed_id,
                show_help,
                help_scroll: &mut help_scroll,
                mention_picker: mention_picker.as_ref(),
                mention_query: &picker_query_str,
                mention_candidates: &picker_candidates,
                scroll_offset: &mut scroll_offset,
                unread_below: &mut unread_below,
                visible_feed_id_range: &mut visible_feed_id_range,
                emote_renderer: &emote_renderer,
            };
            render_tui_frame(state)?;
            dirty = false;
        }

        // 3. 非阻塞轮询键盘与窗口缩放事件 (40ms 响应周期)
        if event::poll(Duration::from_millis(40)).map_err(BiliLiveError::Io)? {
            match event::read().map_err(BiliLiveError::Io)? {
                Event::Resize(_, _) => {
                    if emote_renderer.refresh_cell_size()
                        && let Some(ref tx) = emote_req_tx
                    {
                        let mut re_urls = Vec::new();
                        let mut re_unres = Vec::new();
                        let empty = HashMap::new();
                        for item in &feed {
                            match &item.kind {
                                FeedItemKind::Danmaku {
                                    text,
                                    emotes,
                                    sticker_url,
                                    ..
                                } => {
                                    let (u, r) = emote_renderer.inspect_uncached_for_tui(
                                        text,
                                        emotes,
                                        sticker_url.as_deref(),
                                    );
                                    re_urls.extend(u);
                                    re_unres.extend(r);
                                }
                                FeedItemKind::SuperChat { text, .. } => {
                                    let (u, r) =
                                        emote_renderer.inspect_uncached_for_tui(text, &empty, None);
                                    re_urls.extend(u);
                                    re_unres.extend(r);
                                }
                                _ => {}
                            }
                        }
                        if !re_urls.is_empty() || !re_unres.is_empty() {
                            let _ = tx.send((re_urls, re_unres));
                        }
                    }
                    dirty = true;
                }
                Event::Key(KeyEvent {
                    code,
                    modifiers,
                    kind: KeyEventKind::Press | KeyEventKind::Repeat,
                    ..
                }) => {
                    dirty = true;
                    if show_help {
                        match (code, modifiers) {
                            (c, m) if is_ctrl_char(c, m, 'c') => break,
                            (KeyCode::Esc | KeyCode::Enter, _) => {
                                show_help = false;
                                help_scroll = 0;
                            }
                            (KeyCode::Char(' ' | 'q' | 'Q'), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT) =>
                            {
                                show_help = false;
                                help_scroll = 0;
                            }
                            (c, m) if is_ctrl_char(c, m, 'g') || is_help_shortcut(c, m) => {
                                show_help = false;
                                help_scroll = 0;
                            }
                            (c, m) if c == KeyCode::Up || is_ctrl_char(c, m, 'p') => {
                                help_scroll = help_scroll.saturating_sub(1);
                            }
                            (c, m) if c == KeyCode::Down || is_ctrl_char(c, m, 'n') => {
                                help_scroll = help_scroll.saturating_add(1);
                            }
                            (c, m) if c == KeyCode::PageUp || is_alt_char(c, m, 'v') => {
                                help_scroll = help_scroll.saturating_sub(6);
                            }
                            (c, m) if c == KeyCode::PageDown || is_ctrl_char(c, m, 'v') => {
                                help_scroll = help_scroll.saturating_add(6);
                            }
                            (c, m) if c == KeyCode::Home || is_alt_less(c, m) => {
                                help_scroll = 0;
                            }
                            (c, m) if c == KeyCode::End || is_alt_greater(c, m) => {
                                help_scroll = usize::MAX;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match (code, modifiers) {
                        (KeyCode::Esc, _) => {
                            if mention_picker.is_some() {
                                mention_picker = None;
                            } else if selected_feed_id.is_some() {
                                selected_feed_id = None;
                            } else if !input_chars.is_empty() {
                                input_chars.clear();
                                cursor_idx = 0;
                                input_history.reset_nav();
                            } else if reply_target.is_some() {
                                reply_target = None;
                            } else {
                                break;
                            }
                        }
                        // Emacs 取消当前操作（不退出聊天室）
                        (c, m) if is_ctrl_char(c, m, 'g') => {
                            if mention_picker.is_some() {
                                mention_picker = None;
                            } else if selected_feed_id.is_some() {
                                selected_feed_id = None;
                            } else if reply_target.is_some() {
                                reply_target = None;
                            } else if !input_chars.is_empty() {
                                input_chars.clear();
                                cursor_idx = 0;
                                input_history.reset_nav();
                            }
                        }
                        (c, m) if is_ctrl_char(c, m, 'c') => break,
                        // Emacs Ctrl+D：有字时删除光标处字符，空输入时退出
                        (c, m) if is_ctrl_char(c, m, 'd') => {
                            if input_chars.is_empty() {
                                break;
                            }
                            if cursor_idx < input_chars.len() {
                                input_chars.remove(cursor_idx);
                                input_history.reset_nav();
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            }
                        }
                        (c, m) if is_ctrl_char(c, m, 't') => {
                            show_enter = !show_enter;
                        }
                        (c, m) if is_ctrl_char(c, m, 'l') => {
                            feed.clear();
                            selected_feed_id = None;
                            visible_feed_id_range = None;
                            scroll_offset = 0;
                            unread_below = 0;
                        }
                        (c, m) if is_help_shortcut(c, m) => {
                            show_help = true;
                            help_scroll = 0;
                        }
                        // Ctrl+P / Ctrl+N：在聊天评论流中向上 / 向下移动光标（@浮层打开时选候选）
                        (c, m) if is_ctrl_char(c, m, 'p') => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected = p.selected.saturating_sub(1);
                                }
                            } else {
                                let vis_range = if scroll_offset > 0 {
                                    visible_feed_id_range
                                } else {
                                    None
                                };
                                step_feed_selection(
                                    &feed,
                                    &mut selected_feed_id,
                                    true,
                                    show_enter,
                                    self_uid,
                                    vis_range,
                                );
                            }
                        }
                        (c, m) if is_ctrl_char(c, m, 'n') => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected = (p.selected + 1).min(cands.len() - 1);
                                }
                            } else {
                                let vis_range = if scroll_offset > 0 {
                                    visible_feed_id_range
                                } else {
                                    None
                                };
                                step_feed_selection(
                                    &feed,
                                    &mut selected_feed_id,
                                    false,
                                    show_enter,
                                    self_uid,
                                    vis_range,
                                );
                                if selected_feed_id.is_none() {
                                    scroll_offset = 0;
                                    unread_below = 0;
                                }
                            }
                        }
                        // 选中消息后按 r（或 Ctrl+R）回复当前光标位置的评论
                        (KeyCode::Char('r' | 'R'), m)
                            if selected_feed_id.is_some()
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            if let Some(sel_id) = selected_feed_id.take() {
                                if !can_send {
                                    push_feed(
                                        &mut feed,
                                        &mut next_feed_id,
                                        now_hhmmss(),
                                        FeedItemKind::System {
                                            is_error: true,
                                            message: "当前未登录，无法回复弹幕；请退出后执行 `bit auth login`"
                                                .to_string(),
                                        },
                                        false,
                                        &mut unread_below,
                                    );
                                    scroll_offset = 0;
                                    unread_below = 0;
                                } else if let Some(target) = feed
                                    .iter()
                                    .find(|item| item.id == sel_id)
                                    .and_then(|item| item.reply_info(self_uid))
                                {
                                    apply_reply_target(
                                        target,
                                        &mut reply_target,
                                        &mut input_chars,
                                        &mut cursor_idx,
                                    );
                                    mention_picker = None;
                                    input_history.reset_nav();
                                }
                            }
                        }
                        (c, m) if is_ctrl_char(c, m, 'e') => {
                            cursor_idx = input_chars.len();
                            if scroll_offset > 0 && input_chars.is_empty() {
                                selected_feed_id = None;
                                scroll_offset = 0;
                                unread_below = 0;
                            }
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (KeyCode::Up, m) if m.contains(KeyModifiers::SHIFT) => {
                            selected_feed_id = None;
                            scroll_offset = scroll_offset.saturating_add(1);
                        }
                        (KeyCode::Down, m) if m.contains(KeyModifiers::SHIFT) => {
                            selected_feed_id = None;
                            scroll_offset = scroll_offset.saturating_sub(1);
                            if scroll_offset == 0 {
                                unread_below = 0;
                            }
                        }
                        (KeyCode::Up, _) => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected = p.selected.saturating_sub(1);
                                }
                            } else {
                                selected_feed_id = None;
                                input_history.prev(&mut input_chars, &mut cursor_idx);
                            }
                        }
                        (KeyCode::Down, _) => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected = (p.selected + 1).min(cands.len() - 1);
                                }
                            } else {
                                selected_feed_id = None;
                                input_history.next(&mut input_chars, &mut cursor_idx);
                            }
                        }
                        // 翻页：PgUp/PgDn + Emacs Alt+V（上翻页）/ Ctrl+V（下翻页），@浮层打开时翻候选页
                        (c, m) if c == KeyCode::PageUp || is_alt_char(c, m, 'v') => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected = p.selected.saturating_sub(MAX_PICKER_ROWS);
                                }
                            } else {
                                selected_feed_id = None;
                                scroll_offset = scroll_offset.saturating_add(10);
                            }
                        }
                        (c, m) if c == KeyCode::PageDown || is_ctrl_char(c, m, 'v') => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(p) = mention_picker.as_mut()
                                    && !cands.is_empty()
                                {
                                    p.selected =
                                        (p.selected + MAX_PICKER_ROWS).min(cands.len() - 1);
                                }
                            } else {
                                selected_feed_id = None;
                                scroll_offset = scroll_offset.saturating_sub(10);
                                if scroll_offset == 0 {
                                    unread_below = 0;
                                }
                            }
                        }
                        // Emacs Alt+< / Alt+>：跳到弹幕顶部 / 回到底部（兼容 Kitty 协议的 Alt+Shift+,/.）
                        (c, m) if is_alt_less(c, m) => {
                            selected_feed_id = None;
                            scroll_offset = usize::MAX;
                        }
                        (c, m) if is_alt_greater(c, m) => {
                            selected_feed_id = None;
                            scroll_offset = 0;
                            unread_below = 0;
                        }
                        (KeyCode::Tab, _) => {
                            if mention_picker.is_some() {
                                let (_, cands) = sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                                if let Some(sel) = mention_picker
                                    .as_ref()
                                    .and_then(|p| cands.get(p.selected))
                                {
                                    accept_mention_candidate(
                                        sel,
                                        &mut mention_picker,
                                        &mut reply_target,
                                        &mut input_chars,
                                        &mut cursor_idx,
                                    );
                                    input_history.reset_nav();
                                }
                            }
                        }
                        (KeyCode::End, m)
                            if m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            selected_feed_id = None;
                            scroll_offset = 0;
                            unread_below = 0;
                        }
                        // 光标移动：←/→ + Emacs Ctrl+B/F（按字）+ Alt+B/F（按词）
                        (c, m) if c == KeyCode::Left || is_ctrl_char(c, m, 'b') => {
                            cursor_idx = cursor_idx.saturating_sub(1);
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (c, m) if c == KeyCode::Right || is_ctrl_char(c, m, 'f') => {
                            if cursor_idx < input_chars.len() {
                                cursor_idx += 1;
                            }
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (c, m) if is_alt_char(c, m, 'b') => {
                            cursor_idx = backward_word_idx(&input_chars, cursor_idx);
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (c, m) if is_alt_char(c, m, 'f') => {
                            cursor_idx = forward_word_idx(&input_chars, cursor_idx);
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (c, m) if c == KeyCode::Home || is_ctrl_char(c, m, 'a') => {
                            cursor_idx = 0;
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (KeyCode::End, _) => {
                            cursor_idx = input_chars.len();
                            if scroll_offset > 0 && input_chars.is_empty() {
                                selected_feed_id = None;
                                scroll_offset = 0;
                                unread_below = 0;
                            }
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        (c, m) if is_ctrl_char(c, m, 'u') => {
                            input_chars.drain(..cursor_idx);
                            cursor_idx = 0;
                            mention_picker = None;
                            input_history.reset_nav();
                        }
                        // Emacs Ctrl+K：删至行尾
                        (c, m) if is_ctrl_char(c, m, 'k') => {
                            input_chars.truncate(cursor_idx);
                            input_history.reset_nav();
                            sync_mention_picker(
                                &mut mention_picker,
                                &input_chars,
                                cursor_idx,
                                &mention_dir,
                            );
                        }
                        // Emacs Alt+D：向后删词
                        (c, m) if is_alt_char(c, m, 'd') => {
                            if kill_word_forward(&mut input_chars, cursor_idx) {
                                input_history.reset_nav();
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            }
                        }
                        (c, m) if is_ctrl_char(c, m, 'w') => {
                            let new_idx = backward_word_idx(&input_chars, cursor_idx);
                            if new_idx < cursor_idx {
                                input_chars.drain(new_idx..cursor_idx);
                                cursor_idx = new_idx;
                                input_history.reset_nav();
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            }
                        }
                        (KeyCode::Backspace, _) => {
                            selected_feed_id = None;
                            if cursor_idx > 0 {
                                cursor_idx -= 1;
                                input_chars.remove(cursor_idx);
                                input_history.reset_nav();
                                if let Some(p) = mention_picker.as_mut() {
                                    p.selected = 0;
                                }
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            } else if input_chars.is_empty() && reply_target.is_some() {
                                reply_target = None;
                            }
                        }
                        (KeyCode::Delete, _) => {
                            if cursor_idx < input_chars.len() {
                                input_chars.remove(cursor_idx);
                                input_history.reset_nav();
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            }
                        }
                        (KeyCode::Enter, _) => {
                            if handle_mention_picker_enter(
                                &mut mention_picker,
                                &mut reply_target,
                                &mut input_chars,
                                &mut cursor_idx,
                                &mention_dir,
                                &mut input_history,
                            ) {
                                continue;
                            }

                            selected_feed_id = None;
                            let raw: String = input_chars.iter().collect();
                            let msg_to_send = raw.trim().to_string();
                            input_chars.clear();
                            cursor_idx = 0;

                            if msg_to_send.is_empty() {
                                input_history.reset_nav();
                                scroll_offset = 0;
                                unread_below = 0;
                                continue;
                            }

                            let char_cnt = msg_to_send.chars().count();
                            if char_cnt > DANMAKU_CHAR_LIMIT {
                                push_feed(
                                    &mut feed,
                                    &mut next_feed_id,
                                    now_hhmmss(),
                                    FeedItemKind::System {
                                        is_error: true,
                                        message: format!(
                                            "弹幕字数超限 ({char_cnt}/{DANMAKU_CHAR_LIMIT} 字)，请精简后再发"
                                        ),
                                    },
                                    false,
                                    &mut unread_below,
                                );
                                scroll_offset = 0;
                                unread_below = 0;
                                // 保留原输入供用户删减
                                input_chars = msg_to_send.chars().collect();
                                cursor_idx = input_chars.len();
                                input_history.reset_nav();
                                continue;
                            }

                            let Some(ref ck) = cookies else {
                                input_history.reset_nav();
                                push_feed(
                                    &mut feed,
                                    &mut next_feed_id,
                                    now_hhmmss(),
                                    FeedItemKind::System {
                                        is_error: true,
                                        message: "当前未登录，无法发送弹幕；请退出后执行 `bit auth login`"
                                            .to_string(),
                                    },
                                    false,
                                    &mut unread_below,
                                );
                                scroll_offset = 0;
                                unread_below = 0;
                                continue;
                            };
                            if ck.sessdata.is_empty() || ck.bili_jct.is_empty() {
                                input_history.reset_nav();
                                push_feed(
                                    &mut feed,
                                    &mut next_feed_id,
                                    now_hhmmss(),
                                    FeedItemKind::System {
                                        is_error: true,
                                        message: "当前凭证缺少 CSRF (bili_jct)，请执行 `bit auth login` 重新登录"
                                            .to_string(),
                                    },
                                    false,
                                    &mut unread_below,
                                );
                                scroll_offset = 0;
                                unread_below = 0;
                                continue;
                            }

                            input_history.push(&msg_to_send);

                            let send_id = next_send_id;
                            next_send_id = next_send_id.saturating_add(1);
                            self_echo_tracker.on_send_start(
                                send_id,
                                msg_to_send.clone(),
                                Instant::now(),
                            );

                            let active_reply = reply_target.take();
                            let api_reply = active_reply.as_ref().map(|r| LiveDanmakuReply {
                                reply_mid: r.uid,
                                reply_dmid: r.dmid.clone(),
                            });
                            let reply_mid_echo = active_reply.as_ref().map(|r| r.uid);
                            let reply_uname_echo = active_reply.map(|r| r.uname);

                            let ck_clone = ck.clone();
                            let tx_done = ui_tx.clone();
                            let target_room = ctx.room_id;
                            std::thread::spawn(move || {
                                match crate::api::live::send_live_danmaku_with_reply(
                                    &ck_clone,
                                    target_room,
                                    &msg_to_send,
                                    api_reply.as_ref(),
                                ) {
                                    Ok(_) => {
                                        let _ = tx_done.send(UiMsg::SendDone {
                                            send_id,
                                            text: msg_to_send,
                                            reply_mid: reply_mid_echo,
                                            reply_uname: reply_uname_echo,
                                        });
                                    }
                                    Err(e) => {
                                        let _ = tx_done.send(UiMsg::SendErr {
                                            send_id,
                                            err: e.to_string(),
                                        });
                                    }
                                }
                            });
                        }
                        (KeyCode::Char(c), m)
                            if !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            selected_feed_id = None;
                            let inserted_idx = cursor_idx;
                            input_chars.insert(cursor_idx, c);
                            cursor_idx += 1;
                            input_history.reset_nav();
                            if c == '@'
                                && can_send
                                && mention_picker.is_none()
                                && should_open_mention_picker(&input_chars, inserted_idx)
                            {
                                mention_picker = Some(MentionPicker {
                                    at_idx: inserted_idx,
                                    selected: 0,
                                });
                            } else if let Some(p) = mention_picker.as_mut() {
                                p.selected = 0;
                                sync_mention_picker(
                                    &mut mention_picker,
                                    &input_chars,
                                    cursor_idx,
                                    &mention_dir,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    Ok(())
}

fn push_feed(
    feed: &mut VecDeque<FeedItem>,
    next_id: &mut u64,
    time: String,
    kind: FeedItemKind,
    is_scrolled: bool,
    unread_below: &mut usize,
) -> u64 {
    if feed.len() >= MAX_CHAT_ITEMS {
        feed.pop_front();
    }
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    feed.push_back(FeedItem { id, time, kind });
    if is_scrolled {
        *unread_below = unread_below.saturating_add(1);
    }
    id
}

fn apply_emotes_and_sticker_backfill(
    item: &mut FeedItem,
    emotes: &HashMap<String, String>,
    clean_sticker: Option<&str>,
) -> bool {
    let FeedItemKind::Danmaku {
        is_self: true,
        emotes: item_emotes,
        sticker_url: item_sticker,
        ..
    } = &mut item.kind
    else {
        return false;
    };
    let needs_emote = emotes.iter().any(|(k, v)| {
        let k_clean = k.trim();
        if k_clean.is_empty() {
            return false;
        }
        match item_emotes.get(k_clean) {
            None => true,
            Some(existing) => existing.trim().is_empty() && !v.trim().is_empty(),
        }
    });
    let needs_sticker = clean_sticker.is_some()
        && item_sticker
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
    if !needs_emote && !needs_sticker {
        return false;
    }
    for (k, v) in emotes {
        let k_clean = k.trim();
        if k_clean.is_empty() {
            continue;
        }
        let v_clean = v.trim();
        match item_emotes.get_mut(k_clean) {
            Some(existing) if existing.trim().is_empty() && !v_clean.is_empty() => {
                *existing = v_clean.to_string();
            }
            None => {
                item_emotes.insert(k_clean.to_string(), v_clean.to_string());
            }
            _ => {}
        }
    }
    if needs_sticker {
        *item_sticker = clean_sticker.map(str::to_string);
    }
    true
}

/// 当 WS `is_self` 广播因本地回显去重被跳过时，将服务端携带的房间专属 `emotes` / `sticker_url`
/// 回填到对应的本地 `is_self` 弹幕条目：
/// - 优先按 `SelfEchoTracker` 绑定的精确 `local_feed_id` 命中（严格 FIFO，且原条目已被淘汰时绝不误改历史旧消息）
/// - 仅在未绑定 `local_feed_id` 时回退到按文案匹配最近一条本地 `is_self` 条目
fn backfill_self_echo_emotes(
    feed: &mut VecDeque<FeedItem>,
    local_feed_id: Option<u64>,
    text: &str,
    emotes: &HashMap<String, String>,
    sticker_url: Option<&str>,
) -> bool {
    let clean_sticker = sticker_url.map(str::trim).filter(|s| !s.is_empty());
    let has_valid_emote = emotes.keys().any(|k| !k.trim().is_empty());
    if !has_valid_emote && clean_sticker.is_none() {
        return false;
    }

    if let Some(target_id) = local_feed_id {
        return feed
            .iter_mut()
            .rev()
            .find(|item| item.id == target_id)
            .is_some_and(|item| apply_emotes_and_sticker_backfill(item, emotes, clean_sticker));
    }

    for item in feed.iter_mut().rev() {
        let matches_text = matches!(
            &item.kind,
            FeedItemKind::Danmaku {
                is_self: true,
                text: item_text,
                ..
            } if item_text == text
        );
        if matches_text && apply_emotes_and_sticker_backfill(item, emotes, clean_sticker) {
            return true;
        }
    }

    false
}

/// 处理 WS `is_self` 弹幕去重：若已被本地回显覆盖，则回填服务端下发的房间专属表情/贴纸并触发预取，返回 `true` 表示跳过重复插入
fn try_dedup_ws_self_danmaku<F>(
    self_echo_tracker: &mut SelfEchoTracker,
    feed: &mut VecDeque<FeedItem>,
    text: &str,
    emotes: &HashMap<String, String>,
    sticker_url: Option<&str>,
    now: Instant,
    queue_emote_prefetch: F,
) -> bool
where
    F: FnOnce(&str, &HashMap<String, String>, Option<&str>),
{
    match self_echo_tracker.on_ws_self_danmaku_decision(text, now) {
        WsSelfEchoDecision::Display => false,
        WsSelfEchoDecision::SkipLocalEcho { local_feed_id } => {
            if backfill_self_echo_emotes(feed, local_feed_id, text, emotes, sticker_url) {
                queue_emote_prefetch(text, emotes, sticker_url);
            }
            true
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ViewportLayout {
    start_idx: usize,
    end_idx: usize,
    visible_slots: usize,
    show_banner: bool,
}

/// 计算弹幕滚动视口的最终窗口、横幅保留行与未读计数状态（保证同参数二次调用幂等、无 `上移 0 行` 幽灵横幅与超长消息振荡）
fn compute_viewport_layout(
    total_lines: usize,
    viewport_height: usize,
    selected_range: Option<(usize, usize)>,
    scroll_offset: &mut usize,
    unread_below: &mut usize,
) -> ViewportLayout {
    let viewport_height = viewport_height.max(1);
    if total_lines <= viewport_height {
        *scroll_offset = 0;
        *unread_below = 0;
        return ViewportLayout {
            start_idx: 0,
            end_idx: total_lines,
            visible_slots: viewport_height,
            show_banner: false,
        };
    }

    let can_banner = viewport_height >= 2;
    let banner_slots = if can_banner {
        viewport_height - 1
    } else {
        viewport_height
    };
    let max_scroll_banner = total_lines.saturating_sub(banner_slots);

    match selected_range {
        None => {
            if *scroll_offset == 0 {
                *unread_below = 0;
                ViewportLayout {
                    start_idx: total_lines - viewport_height,
                    end_idx: total_lines,
                    visible_slots: viewport_height,
                    show_banner: false,
                }
            } else {
                *scroll_offset = (*scroll_offset).min(max_scroll_banner);
                let end_idx = total_lines.saturating_sub(*scroll_offset);
                let start_idx = end_idx.saturating_sub(banner_slots);
                ViewportLayout {
                    start_idx,
                    end_idx,
                    visible_slots: banner_slots,
                    show_banner: can_banner,
                }
            }
        }
        Some((sel_start, sel_end)) => {
            let sel_start = sel_start.min(total_lines);
            let sel_end = sel_end.min(total_lines).max(sel_start);
            let bottom_start = total_lines - viewport_height;

            if *scroll_offset == 0 {
                if sel_start >= bottom_start {
                    *unread_below = 0;
                    return ViewportLayout {
                        start_idx: bottom_start,
                        end_idx: total_lines,
                        visible_slots: viewport_height,
                        show_banner: false,
                    };
                }
                let new_end = (sel_start + banner_slots).min(total_lines);
                *scroll_offset = total_lines.saturating_sub(new_end).min(max_scroll_banner);
            } else {
                *scroll_offset = (*scroll_offset).min(max_scroll_banner);
                let cur_end = total_lines.saturating_sub(*scroll_offset);
                let cur_start = cur_end.saturating_sub(banner_slots);
                if sel_start >= bottom_start && sel_end > cur_end {
                    // 选中项完整落入无横幅底部视口内时直接归零，避免满屏高的最新评论被横幅截断末行
                    *scroll_offset = 0;
                } else if sel_end.saturating_sub(sel_start) > banner_slots || sel_start < cur_start
                {
                    let new_end = (sel_start + banner_slots).min(total_lines);
                    *scroll_offset = total_lines.saturating_sub(new_end).min(max_scroll_banner);
                } else if sel_end > cur_end {
                    *scroll_offset = total_lines.saturating_sub(sel_end).min(max_scroll_banner);
                }
            }

            if *scroll_offset == 0 {
                *unread_below = 0;
                ViewportLayout {
                    start_idx: total_lines - viewport_height,
                    end_idx: total_lines,
                    visible_slots: viewport_height,
                    show_banner: false,
                }
            } else {
                let end_idx = total_lines.saturating_sub(*scroll_offset);
                let start_idx = end_idx.saturating_sub(banner_slots);
                ViewportLayout {
                    start_idx,
                    end_idx,
                    visible_slots: banner_slots,
                    show_banner: can_banner,
                }
            }
        }
    }
}

fn format_mention_picker_row(
    cand: &MentionCandidate,
    is_sel: bool,
    row_inner: usize,
    use_color: bool,
) -> String {
    let marker = if is_sel { "▸ " } else { "  " };
    let tag_txt = format!("[{}]", cand.tag);
    let fixed_w = display_width(marker) + display_width(&tag_txt) + 1;
    let uid_suffix = if cand.uid > 0 && row_inner >= 36 {
        let candidate_uid = format!("  UID:{}", cand.uid);
        if display_width(&candidate_uid) + fixed_w + 6 <= row_inner {
            candidate_uid
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let left_budget = row_inner.saturating_sub(display_width(&uid_suffix));
    let name_budget = left_budget.saturating_sub(fixed_w);
    let name_trunc = truncate_to_width(&format!("@{}", cand.uname), name_budget);
    let used_w = display_width(marker)
        + display_width(&name_trunc)
        + 1
        + display_width(&tag_txt)
        + display_width(&uid_suffix);
    let pad = " ".repeat(row_inner.saturating_sub(used_w));

    if use_color {
        let marker_styled = if is_sel {
            marker.with(BILI_PINK).bold().to_string()
        } else {
            marker.to_string()
        };
        let name_styled = if is_sel {
            name_trunc.as_str().with(BILI_PINK).bold().to_string()
        } else {
            name_trunc.as_str().bold().to_string()
        };
        let tag_styled = if cand.is_anchor {
            tag_txt.as_str().with(BILI_PINK).to_string()
        } else if cand.priority == MentionPriority::Active {
            tag_txt.as_str().with(BILI_CYAN).to_string()
        } else {
            tag_txt.as_str().dark_grey().to_string()
        };
        format!(
            "{} {}{} {}{}{} {}",
            "│".dark_grey(),
            marker_styled,
            name_styled,
            tag_styled,
            pad,
            uid_suffix.as_str().dark_grey(),
            "│".dark_grey()
        )
    } else {
        format!("│ {marker}{name_trunc} {tag_txt}{pad}{uid_suffix} │")
    }
}

struct RenderState<'a> {
    room_id: i64,
    room_title: &'a str,
    area_name: &'a str,
    anchor_name: &'a str,
    is_live: bool,
    online: u64,
    watched: &'a str,
    likes: u64,
    popularity: u32,
    ws_connected: bool,
    show_enter: bool,
    can_send: bool,
    feed: &'a VecDeque<FeedItem>,
    input_chars: &'a [char],
    cursor_idx: usize,
    reply_target: Option<&'a ReplyTarget>,
    selected_feed_id: Option<u64>,
    show_help: bool,
    help_scroll: &'a mut usize,
    mention_picker: Option<&'a MentionPicker>,
    mention_query: &'a str,
    mention_candidates: &'a [MentionCandidate],
    scroll_offset: &'a mut usize,
    unread_below: &'a mut usize,
    visible_feed_id_range: &'a mut Option<(u64, u64)>,
    emote_renderer: &'a EmoteRenderer,
}

fn render_tui_frame(state: RenderState<'_>) -> Result<()> {
    let (cols_u16, rows_u16) = crossterm::terminal::size().unwrap_or((88, 26));
    let cols = (cols_u16 as usize).max(40);
    let rows = (rows_u16 as usize).max(10);
    let use_color = color_enabled();
    let is_kitty = state.emote_renderer.is_kitty();
    let use_sync = state.emote_renderer.is_graphical();

    let mut stdout = std::io::stdout();
    if use_sync {
        write!(stdout, "{SYNC_OUTPUT_BEGIN}").ok();
    }
    queue!(stdout, Hide, MoveTo(0, 0)).map_err(BiliLiveError::Io)?;
    if is_kitty {
        // Kitty Graphics 位于独立图层，重绘帧前必须清除旧放置避免滚屏残影
        write!(stdout, "{KITTY_DELETE_ALL}").ok();
    }

    // ── 顶部第 0 行：房间标题栏 ──
    let live_badge = if state.is_live {
        "● 直播中"
    } else {
        "○ 未开播"
    };
    let anchor_part = if state.anchor_name.is_empty() {
        String::new()
    } else {
        format!(" · 主播: {}", state.anchor_name)
    };
    let area_part = if state.area_name.is_empty() {
        String::new()
    } else {
        format!(" [{}]", state.area_name)
    };
    let header_plain = format!(
        " 📺 #{} {} · {}{}{}",
        state.room_id, live_badge, state.room_title, area_part, anchor_part
    );
    let header_trunc = truncate_to_width(&header_plain, cols.saturating_sub(1));
    if use_color {
        let live_styled = if state.is_live {
            live_badge.green().bold().to_string()
        } else {
            live_badge.dark_grey().to_string()
        };
        let rest_budget = cols.saturating_sub(
            display_width(&format!(" 📺 #{} {} · ", state.room_id, live_badge)) + 1,
        );
        let title_and_meta = truncate_to_width(
            &format!("{}{}{}", state.room_title, area_part, anchor_part),
            rest_budget,
        );
        write!(
            stdout,
            " {} {} {} {} {}\x1b[K\r\n",
            "📺".with(BILI_PINK),
            format!("#{}", state.room_id).with(BILI_CYAN).bold(),
            live_styled,
            "·".dark_grey(),
            title_and_meta.bold()
        )
        .ok();
    } else {
        write!(stdout, "{}\x1b[K\r\n", header_trunc).ok();
    }

    // ── 顶部第 1 行：实时指标状态栏 ──
    let conn_txt = if state.ws_connected {
        "● 已连接"
    } else {
        "◌ 连接中"
    };
    let enter_txt = if state.show_enter { "开" } else { "关" };
    let stats_plain = format!(
        " 🔥 在线 {}  ·  👀 看过 {}  ·  👍 点赞 {}  ·  人气 {}  ·  {}  ·  进房提示: {}",
        state.online, state.watched, state.likes, state.popularity, conn_txt, enter_txt
    );
    let stats_trunc = truncate_to_width(&stats_plain, cols.saturating_sub(1));
    if use_color {
        write!(stdout, "\x1b[K{}\r\n", stats_trunc.as_str().dark_grey()).ok();
    } else {
        write!(stdout, "\x1b[K{}\r\n", stats_trunc).ok();
    }

    // ── 顶部第 2 行：分隔线 ──
    let sep = "─".repeat(cols);
    if use_color {
        write!(stdout, "{}\r\n", sep.as_str().dark_grey()).ok();
    } else {
        write!(stdout, "{sep}\r\n").ok();
    }

    // 布局高度：顶部 3 行 + 底部 4 行（输入框顶边 + 输入行 + 输入框底边 + 快捷键提示）
    let footer_rows = 4usize;
    let header_rows = 3usize;
    let chat_height = rows.saturating_sub(header_rows + footer_rows).max(2);

    // 若 @ 提及候选浮层处于打开状态，从聊天区底部让出精确行数渲染候选框，避免遮挡输入框光标
    let max_picker_items = if state.mention_picker.is_some() {
        chat_height.saturating_sub(3).min(MAX_PICKER_ROWS)
    } else {
        0
    };
    let (picker_body_rows, picker_total_rows) = if state.mention_picker.is_some() && max_picker_items > 0 {
        let body = state.mention_candidates.len().clamp(1, max_picker_items);
        (body, 1 + body)
    } else {
        (0, 0)
    };
    let viewport_height = chat_height.saturating_sub(picker_total_rows).max(1);

    // ── 中部弹幕滚动视口 ──
    let mut visual_lines: Vec<(String, u8)> = Vec::with_capacity(viewport_height * 2);
    // tag: 0 = 普通行, 1 = 选中消息首行, 2 = 选中消息续行
    let content_width = cols.saturating_sub(3).max(20);
    let mut selected_range: Option<(usize, usize)> = None;
    let mut item_ranges: Vec<(u64, usize, usize)> = Vec::with_capacity(state.feed.len());
    let disabled_emotes = EmoteRenderer::disabled();
    // 帮助弹窗覆盖画面中部时暂以文本渲染背景弹幕，避免图形图层穿透遮挡弹窗内容
    let feed_emote_renderer = if state.show_help && state.emote_renderer.is_graphical() {
        &disabled_emotes
    } else {
        state.emote_renderer
    };
    for item in state.feed {
        if !item.is_visible(state.show_enter) {
            continue;
        }
        let is_selected = state.selected_feed_id == Some(item.id);
        let start = visual_lines.len();
        let mut item_lines = Vec::new();
        render_feed_item_lines_with_emotes(
            item,
            content_width,
            use_color,
            feed_emote_renderer,
            &mut item_lines,
        );
        for (idx, line) in item_lines.into_iter().enumerate() {
            let tag = if is_selected {
                if idx == 0 { 1 } else { 2 }
            } else {
                0
            };
            visual_lines.push((line, tag));
        }
        if visual_lines.len() > start {
            item_ranges.push((item.id, start, visual_lines.len()));
            if is_selected {
                selected_range = Some((start, visual_lines.len()));
            }
        }
    }

    let layout = compute_viewport_layout(
        visual_lines.len(),
        viewport_height,
        selected_range,
        state.scroll_offset,
        state.unread_below,
    );
    let mut vis_first: Option<u64> = None;
    let mut vis_last: Option<u64> = None;
    for &(id, start, end) in &item_ranges {
        if end > layout.start_idx && start < layout.end_idx {
            if vis_first.is_none() {
                vis_first = Some(id);
            }
            vis_last = Some(id);
        }
    }
    *state.visible_feed_id_range = vis_first.zip(vis_last);

    let slice = &visual_lines[layout.start_idx..layout.end_idx];

    let empty_top = layout.visible_slots.saturating_sub(slice.len());
    for _ in 0..empty_top {
        write!(stdout, "\x1b[K\r\n").ok();
    }
    for (line, sel_tag) in slice {
        match sel_tag {
            1 => {
                if use_color {
                    write!(stdout, "\x1b[K{}{line}\r\n", "▸ ".with(BILI_PINK).bold()).ok();
                } else {
                    write!(stdout, "\x1b[K> {line}\r\n").ok();
                }
            }
            2 => {
                if use_color {
                    write!(stdout, "\x1b[K{}{line}\r\n", "│ ".with(BILI_PINK)).ok();
                } else {
                    write!(stdout, "\x1b[K| {line}\r\n").ok();
                }
            }
            _ => {
                write!(stdout, "\x1b[K  {line}\r\n").ok();
            }
        }
    }
    if layout.show_banner {
        let banner_txt = if *state.unread_below > 0 {
            format!(
                " ↓ 历史回看中 (上移 {} 行 · {} 条新消息) ",
                *state.scroll_offset, *state.unread_below
            )
        } else {
            format!(" ↓ 历史回看中 (上移 {} 行) ", *state.scroll_offset)
        };
        let trunc = truncate_to_width(&banner_txt, cols.saturating_sub(2));
        if use_color {
            write!(stdout, "\x1b[K {}\r\n", trunc.with(BILI_PINK).bold()).ok();
        } else {
            write!(stdout, "\x1b[K {trunc}\r\n").ok();
        }
    }

    // ── @ 提及候选浮层（紧贴输入框上方）──
    let box_inner = cols.saturating_sub(4).max(20);
    if let Some(picker) = state.mention_picker
        && picker_total_rows > 0
    {
        let total = state.mention_candidates.len();
        let header_label = if state.mention_query.is_empty() {
            format!("@ 提及观众 ({total}) ")
        } else {
            format!("@ {} ({total}) ", state.mention_query)
        };
        let header_trunc = truncate_to_width(&header_label, box_inner.saturating_sub(3));
        let header_dashes = box_inner.saturating_sub(display_width(&header_trunc) + 2);
        if use_color {
            write!(
                stdout,
                "\x1b[K {}{}{}\r\n",
                "╭─ ".dark_grey(),
                header_trunc.with(BILI_CYAN).bold(),
                format!("{}╮", "─".repeat(header_dashes)).dark_grey()
            )
            .ok();
        } else {
            write!(
                stdout,
                "\x1b[K ╭─ {}{}╮\r\n",
                header_trunc,
                "─".repeat(header_dashes)
            )
            .ok();
        }

        let row_inner = box_inner.saturating_sub(2).max(12);
        if total == 0 {
            let empty_msg = pad_to_width(&truncate_to_width("暂无匹配观众", row_inner), row_inner);
            if use_color {
                write!(
                    stdout,
                    "\x1b[K {} {} {}\r\n",
                    "│".dark_grey(),
                    empty_msg.dark_grey(),
                    "│".dark_grey()
                )
                .ok();
            } else {
                write!(stdout, "\x1b[K │ {empty_msg} │\r\n").ok();
            }
        } else {
            let win_start = if picker.selected >= picker_body_rows {
                picker.selected + 1 - picker_body_rows
            } else {
                0
            };
            let win_end = (win_start + picker_body_rows).min(total);
            for (offset, cand) in state.mention_candidates[win_start..win_end]
                .iter()
                .enumerate()
            {
                let abs_idx = win_start + offset;
                let is_sel = abs_idx == picker.selected;
                let row = format_mention_picker_row(cand, is_sel, row_inner, use_color);
                write!(stdout, "\x1b[K {row}\r\n").ok();
            }
        }
    }

    // ── 底部输入框 (3 行圆角框 + 1 行帮助提示) ──
    let char_count = state.input_chars.len();
    let count_suffix = format!(" ({char_count}/{DANMAKU_CHAR_LIMIT}) ");
    let reply_prefix = "💬 回复 ";
    let reply_at_name = state.reply_target.map(|target| {
        let budget = box_inner
            .saturating_sub(display_width(reply_prefix) + display_width(&count_suffix) + 4)
            .max(6);
        truncate_to_width(&format!("@{}", target.uname), budget)
    });
    let box_label_plain = if !state.can_send {
        "🔒 游客只读模式 ".to_string()
    } else if let Some(ref at_name) = reply_at_name {
        format!("{reply_prefix}{at_name}{count_suffix}")
    } else {
        format!("💬 发送弹幕{count_suffix}")
    };
    let top_dashes = box_inner.saturating_sub(display_width(&box_label_plain) + 2);
    if use_color {
        let count_col = if char_count > DANMAKU_CHAR_LIMIT {
            Color::Red
        } else {
            BILI_PINK
        };
        if let Some(ref at_name) = reply_at_name
            && state.can_send
        {
            write!(
                stdout,
                "\x1b[K {}{}{}{}{}\r\n",
                "╭─ ".dark_grey(),
                reply_prefix.with(count_col).bold(),
                at_name.as_str().with(BILI_CYAN).bold(),
                count_suffix.as_str().with(count_col).bold(),
                format!("{}╮", "─".repeat(top_dashes)).dark_grey()
            )
            .ok();
        } else {
            write!(
                stdout,
                "\x1b[K {}{}{}\r\n",
                "╭─ ".dark_grey(),
                box_label_plain.with(count_col).bold(),
                format!("{}╮", "─".repeat(top_dashes)).dark_grey()
            )
            .ok();
        }
    } else {
        write!(
            stdout,
            "\x1b[K ╭─ {}{}╮\r\n",
            box_label_plain,
            "─".repeat(top_dashes)
        )
        .ok();
    }

    // 计算输入框水平滚动窗口，确保光标始终在可见范围内
    let prompt_str = "❯ ";
    let text_slots = box_inner
        .saturating_sub(display_width(prompt_str) + 2)
        .max(8);
    let (visible_input, cursor_col_offset) =
        slice_input_window(state.input_chars, state.cursor_idx, text_slots);

    let input_row_y = (rows.saturating_sub(3)) as u16;
    if state.input_chars.is_empty() {
        let placeholder_owned;
        let placeholder: &str = if !state.can_send {
            "当前未登录，仅可观看实时弹幕（执行 bit auth login 后可发言）"
        } else if let Some(target) = state.reply_target {
            placeholder_owned = format!("回复 @{}...", target.uname);
            &placeholder_owned
        } else {
            "输入弹幕..."
        };
        let ph_padded = pad_to_width(&truncate_to_width(placeholder, text_slots), text_slots);
        if use_color {
            write!(
                stdout,
                "\x1b[K {} {}{} {}\r\n",
                "│".dark_grey(),
                prompt_str.with(BILI_CYAN).bold(),
                ph_padded.dark_grey(),
                "│".dark_grey()
            )
            .ok();
        } else {
            write!(stdout, "\x1b[K │ {prompt_str}{ph_padded} │\r\n").ok();
        }
    } else {
        let val_padded = pad_to_width(&visible_input, text_slots);
        if use_color {
            write!(
                stdout,
                "\x1b[K {} {}{} {}\r\n",
                "│".dark_grey(),
                prompt_str.with(BILI_CYAN).bold(),
                val_padded,
                "│".dark_grey()
            )
            .ok();
        } else {
            write!(stdout, "\x1b[K │ {prompt_str}{val_padded} │\r\n").ok();
        }
    }

    if use_color {
        write!(
            stdout,
            "\x1b[K {}\r\n",
            format!("╰{}╯", "─".repeat(box_inner)).dark_grey()
        )
        .ok();
    } else {
        write!(stdout, "\x1b[K ╰{}╯\r\n", "─".repeat(box_inner)).ok();
    }

    let help_bar = truncate_to_width(" Ctrl+Shift+? 帮助", cols.saturating_sub(1));
    if use_color {
        write!(stdout, "\x1b[K{}", help_bar.as_str().dark_grey()).ok();
    } else {
        write!(stdout, "\x1b[K{help_bar}").ok();
    }

    if state.show_help {
        render_help_popup(&mut stdout, cols, rows, use_color, state.help_scroll)?;
        queue!(stdout, Hide).map_err(BiliLiveError::Io)?;
    } else {
        // 将真实终端光标精确定位到输入框编辑处，完美适配中文输入法候选框跟随
        let cursor_x = (3 + display_width(prompt_str) + cursor_col_offset) as u16;
        queue!(stdout, MoveTo(cursor_x, input_row_y), Show).map_err(BiliLiveError::Io)?;
    }
    if use_sync {
        write!(stdout, "{SYNC_OUTPUT_END}").ok();
    }
    stdout.flush().map_err(BiliLiveError::Io)?;
    Ok(())
}

fn build_help_modal_lines(inner_w: usize, use_color: bool) -> Vec<String> {
    const SECTIONS: &[(&str, &[(&str, &str)])] = &[
        (
            "@ 提及与回复",
            &[
                ("Ctrl+P / Ctrl+N", "在评论流中向上 / 向下移动光标（浮层打开时选候选）"),
                ("r (选中评论时)", "直接回复光标位置的评论（带原弹幕引用）"),
                ("@关键词", "弹出观众候选（支持昵称或 UID 过滤）"),
                ("↑/↓ · Tab/Enter", "选择并确认候选（发送后自动清除 @）"),
                ("Backspace / Esc", "空输入时取消当前 @ 回复状态"),
            ],
        ),
        (
            "Emacs 行编辑与历史",
            &[
                ("Ctrl+B / Ctrl+F", "光标左移 / 右移一字（Alt+B/F 按词移动）"),
                ("Ctrl+A / Ctrl+E", "移至行首 / 行尾（空输入 Ctrl+E 回到底部）"),
                ("Ctrl+D / Alt+D", "删光标后一字（空行退出）/ 向后删词"),
                ("Ctrl+U / Ctrl+K", "删至行首 / 删至行尾（Ctrl+W 向前删词）"),
                ("↑ / ↓", "切换近期输入历史（自动保留未发草稿）"),
            ],
        ),
        (
            "弹幕翻屏与控制",
            &[
                ("Alt+V / Ctrl+V", "向上 / 向下翻一页（同 PgUp / PgDn）"),
                ("Alt+< / Alt+>", "跳到弹幕顶部 / 回到底部实时流"),
                ("Ctrl+T / Ctrl+L", "开关进房提示 / 清空屏幕"),
                ("Ctrl+Shift+?", "打开 / 关闭本帮助弹窗"),
                ("Ctrl+G / Esc", "取消浮层/选中/@/输入（空行 Esc 或 Ctrl+C 退出）"),
            ],
        ),
    ];

    let mut lines = Vec::new();
    let key_col_w = if inner_w >= 48 { 17usize } else { 15usize };
    let desc_w = inner_w.saturating_sub(2 + key_col_w + 2).max(12);
    let cont_prefix_w = (2 + key_col_w + 2).min(inner_w.saturating_sub(desc_w));
    let cont_prefix = " ".repeat(cont_prefix_w);

    for (sec_idx, (sec_title, rows)) in SECTIONS.iter().enumerate() {
        if sec_idx > 0 {
            lines.push(" ".repeat(inner_w));
        }
        let sec_plain = truncate_to_width(&format!("▸ {sec_title}"), inner_w);
        let sec_pad = " ".repeat(inner_w.saturating_sub(display_width(&sec_plain)));
        if use_color {
            lines.push(format!("{}{sec_pad}", sec_plain.as_str().with(BILI_CYAN).bold()));
        } else {
            lines.push(format!("{sec_plain}{sec_pad}"));
        }

        for (key, desc) in *rows {
            let key_trunc = truncate_to_width(key, key_col_w);
            let key_padded = pad_to_width(&key_trunc, key_col_w);
            let wrapped = wrap_to_width(desc, desc_w);
            for (idx, seg) in wrapped.into_iter().enumerate() {
                if idx == 0 {
                    let used = 2 + display_width(&key_padded) + 2 + display_width(&seg);
                    let trail = " ".repeat(inner_w.saturating_sub(used));
                    if use_color {
                        lines.push(format!(
                            "  {}  {seg}{trail}",
                            key_padded.as_str().bold()
                        ));
                    } else {
                        lines.push(format!("  {key_padded}  {seg}{trail}"));
                    }
                } else {
                    let used = cont_prefix_w + display_width(&seg);
                    let trail = " ".repeat(inner_w.saturating_sub(used));
                    lines.push(format!("{cont_prefix}{seg}{trail}"));
                }
            }
        }
    }
    lines
}

fn render_help_popup(
    stdout: &mut std::io::Stdout,
    cols: usize,
    rows: usize,
    use_color: bool,
    help_scroll: &mut usize,
) -> Result<()> {
    let box_w = cols.saturating_sub(4).clamp(32, 76).min(cols);
    let inner_w = box_w.saturating_sub(4).max(16);
    let content_lines = build_help_modal_lines(inner_w, use_color);

    let max_body_rows = rows.saturating_sub(4).max(3);
    let body_rows = content_lines.len().min(max_body_rows);
    let max_scroll = content_lines.len().saturating_sub(body_rows);
    if *help_scroll > max_scroll {
        *help_scroll = max_scroll;
    }

    let box_h = body_rows + 2;
    let start_x = (cols.saturating_sub(box_w) / 2) as u16;
    let start_y = (rows.saturating_sub(box_h) / 2) as u16;

    // 顶边
    let title_plain = " 直播间聊天室帮助 ";
    let top_inner = box_w.saturating_sub(2);
    let title_trunc = truncate_to_width(title_plain, top_inner.saturating_sub(2));
    let top_right_dashes = top_inner.saturating_sub(1 + display_width(&title_trunc));
    queue!(stdout, MoveTo(start_x, start_y)).map_err(BiliLiveError::Io)?;
    if use_color {
        write!(
            stdout,
            "\x1b[0m{}{}{}\x1b[0m",
            "╭─".with(BILI_CYAN),
            title_trunc.as_str().with(BILI_PINK).bold(),
            format!("{}╮", "─".repeat(top_right_dashes)).with(BILI_CYAN)
        )
        .ok();
    } else {
        write!(stdout, "╭─{title_trunc}{}╮", "─".repeat(top_right_dashes)).ok();
    }

    // 内容行
    let visible = &content_lines[*help_scroll..(*help_scroll + body_rows)];
    for (idx, line) in visible.iter().enumerate() {
        let y = start_y + 1 + idx as u16;
        queue!(stdout, MoveTo(start_x, y)).map_err(BiliLiveError::Io)?;
        if use_color {
            write!(
                stdout,
                "\x1b[0m{} {line} {}\x1b[0m",
                "│".with(BILI_CYAN),
                "│".with(BILI_CYAN)
            )
            .ok();
        } else {
            write!(stdout, "│ {line} │").ok();
        }
    }

    // 底边
    let footer_hint = if max_scroll > 0 {
        " ↑/↓ 滚动 · Esc 关闭 "
    } else {
        " Esc / q 关闭 "
    };
    let footer_trunc = truncate_to_width(footer_hint, top_inner.saturating_sub(2));
    let bot_left_dashes = top_inner.saturating_sub(1 + display_width(&footer_trunc));
    queue!(stdout, MoveTo(start_x, start_y + 1 + body_rows as u16)).map_err(BiliLiveError::Io)?;
    if use_color {
        write!(
            stdout,
            "\x1b[0m{}{}{}\x1b[0m",
            format!("╰{}", "─".repeat(bot_left_dashes)).with(BILI_CYAN),
            footer_trunc.as_str().dark_grey(),
            "─╯".with(BILI_CYAN)
        )
        .ok();
    } else {
        write!(stdout, "╰{}{footer_trunc}─╯", "─".repeat(bot_left_dashes)).ok();
    }

    Ok(())
}

fn build_plain_badge(guard_level: u8, is_admin: bool, medal: Option<&(String, u32)>) -> String {
    let mut parts = Vec::new();
    if is_admin {
        parts.push("[房]".to_string());
    }
    match guard_level {
        1 => parts.push("[总督]".to_string()),
        2 => parts.push("[提督]".to_string()),
        3 => parts.push("[舰长]".to_string()),
        _ => {}
    }
    if let Some((name, lv)) = medal {
        parts.push(format!("[{name} {lv}]"));
    }
    parts.join("")
}

#[cfg(test)]
fn render_feed_item_lines(
    item: &FeedItem,
    max_width: usize,
    use_color: bool,
    out: &mut Vec<String>,
) {
    render_feed_item_lines_with_emotes(item, max_width, use_color, &EmoteRenderer::disabled(), out);
}

fn render_feed_item_lines_with_emotes(
    item: &FeedItem,
    max_width: usize,
    use_color: bool,
    emote_renderer: &EmoteRenderer,
    out: &mut Vec<String>,
) {
    match &item.kind {
        FeedItemKind::Danmaku {
            uname,
            text,
            medal,
            guard_level,
            is_admin,
            is_self,
            color_rgb,
            reply_mid,
            reply_uname,
            mentions_self,
            emotes,
            sticker_url,
            ..
        } => {
            let max_width = max_width.max(4);
            let show_uname = !(*is_self && (uname.is_empty() || uname == "我"));
            let mut prefix_plain = format!("{} ", item.time);
            let badge = build_plain_badge(*guard_level, *is_admin, medal.as_ref());
            if *mentions_self {
                prefix_plain.push_str("[提及我] ");
            }
            if *is_self {
                if show_uname {
                    prefix_plain.push_str("[我] ");
                } else {
                    prefix_plain.push_str("[我]");
                }
            } else if !badge.is_empty() {
                prefix_plain.push_str(&badge);
                prefix_plain.push(' ');
            }
            if show_uname {
                prefix_plain.push_str(uname);
            }
            prefix_plain.push_str(": ");

            let reply_tag = format_reply_tag(*reply_mid, reply_uname.as_deref(), text)
                .map(|t| truncate_to_width(&t, 24));
            if let Some(ref rt) = reply_tag {
                prefix_plain.push_str(rt);
                prefix_plain.push(' ');
            }

            let prefix_w = display_width(&prefix_plain);
            let min_inline_body = 12usize.min(max_width.saturating_sub(2)).max(2);
            let inline_mode = prefix_w + min_inline_body <= max_width;

            let prefix_styled = if use_color {
                let mut s = format!("{} ", item.time.as_str().dark_grey());
                if *mentions_self {
                    s.push_str(&format!("{} ", "[提及我]".yellow().bold()));
                }
                let name_sep = if inline_mode || reply_tag.is_some() {
                    ": "
                } else {
                    ":"
                };
                if *is_self {
                    if show_uname {
                        s.push_str(&format!("{} ", "[我]".with(BILI_PINK).bold()));
                        s.push_str(
                            &format!("{uname}{name_sep}")
                                .with(BILI_PINK)
                                .bold()
                                .to_string(),
                        );
                    } else {
                        s.push_str(
                            &format!("[我]{name_sep}")
                                .with(BILI_PINK)
                                .bold()
                                .to_string(),
                        );
                    }
                } else {
                    if !badge.is_empty() {
                        s.push_str(&format!("{} ", badge.as_str().with(BILI_CYAN)));
                    }
                    s.push_str(&format!("{uname}{name_sep}").bold().to_string());
                }
                if let Some(ref rt) = reply_tag {
                    let rt_sep = if inline_mode { " " } else { "" };
                    let styled_rt = if *mentions_self {
                        format!("{rt}{rt_sep}").yellow().bold().to_string()
                    } else {
                        format!("{rt}{rt_sep}").with(BILI_CYAN).to_string()
                    };
                    s.push_str(&styled_rt);
                }
                s
            } else {
                prefix_plain.clone()
            };

            let style_seg = |seg: &str| -> String {
                if use_color && *mentions_self {
                    seg.yellow().bold().to_string()
                } else if use_color && *color_rgb != 0xFFFFFF && *color_rgb != 0 {
                    let r = ((*color_rgb >> 16) & 0xFF) as u8;
                    let g = ((*color_rgb >> 8) & 0xFF) as u8;
                    let b = (*color_rgb & 0xFF) as u8;
                    seg.with(Color::Rgb { r, g, b }).to_string()
                } else {
                    seg.to_string()
                }
            };

            let resolved = emote_renderer.resolve_live_danmaku_segments_memory_only(
                text,
                emotes,
                sticker_url.as_deref(),
            );

            if inline_mode {
                let body_w = (max_width - prefix_w).max(2);
                let wrapped = wrap_resolved_segments(&resolved, body_w);
                let indent = " ".repeat(prefix_w.min(max_width / 2));
                for (idx, seg_line) in wrapped.iter().enumerate() {
                    let seg_styled =
                        render_segments_line(seg_line, use_color, false, |s| style_seg(s)).text;
                    if idx == 0 {
                        out.push(format!("{prefix_styled}{seg_styled}"));
                    } else {
                        out.push(format!("{indent}{seg_styled}"));
                    }
                }
            } else {
                // 前缀过长时单独占首行并严格截断至 max_width，正文折至下一行缩进渲染，确保不超出终端列宽
                let header_line = if use_color {
                    truncate_ansi_to_width(&prefix_styled, max_width)
                } else {
                    truncate_to_width(prefix_plain.trim_end(), max_width)
                };
                out.push(header_line);
                let has_body = !text.is_empty()
                    || resolved
                        .iter()
                        .any(|seg| !matches!(seg, ResolvedSegment::Text(t) if t.is_empty()));
                if has_body {
                    let indent_w = if max_width >= 24 {
                        9
                    } else {
                        2.min(max_width.saturating_sub(2))
                    };
                    let body_w = max_width.saturating_sub(indent_w).max(2);
                    let indent = " ".repeat(indent_w);
                    for seg_line in wrap_resolved_segments(&resolved, body_w) {
                        let rendered =
                            render_segments_line(&seg_line, use_color, false, |s| style_seg(s))
                                .text;
                        out.push(format!("{indent}{rendered}"));
                    }
                }
            }
        }
        FeedItemKind::SuperChat {
            uname, price, text, ..
        } => {
            let prefix = format!("{} 💎 [SC ¥{price}] {uname}: ", item.time);
            let empty_emotes = HashMap::new();
            let mut segs = vec![ResolvedSegment::Text(prefix)];
            segs.extend(emote_renderer.resolve_segments_memory_only(text, &empty_emotes));
            for seg_line in wrap_resolved_segments(&segs, max_width) {
                let rendered = render_segments_line(&seg_line, use_color, false, |s| {
                    if use_color {
                        s.with(BILI_PINK).bold().to_string()
                    } else {
                        s.to_string()
                    }
                });
                out.push(rendered.text);
            }
        }
        FeedItemKind::Gift {
            uname,
            action,
            gift_name,
            num,
            ..
        } => {
            let line = format!("{} 🎁 {uname} {action} {gift_name} × {num}", item.time);
            let trunc = truncate_to_width(&line, max_width);
            if use_color {
                out.push(trunc.yellow().to_string());
            } else {
                out.push(trunc);
            }
        }
        FeedItemKind::GuardBuy {
            uname,
            guard_name,
            num,
            ..
        } => {
            let line = format!("{} ⚓ {uname} 开通了 {guard_name} × {num}", item.time);
            let trunc = truncate_to_width(&line, max_width);
            if use_color {
                out.push(trunc.with(BILI_PINK).bold().to_string());
            } else {
                out.push(trunc);
            }
        }
        FeedItemKind::Interact {
            uname, kind, medal, ..
        } => {
            let medal_str = medal
                .as_ref()
                .map(|(n, lv)| format!("[{n} {lv}] "))
                .unwrap_or_default();
            let line = format!("{} · {medal_str}{uname} {}", item.time, kind.label());
            let trunc = truncate_to_width(&line, max_width);
            if use_color {
                out.push(trunc.dark_grey().to_string());
            } else {
                out.push(trunc);
            }
        }
        FeedItemKind::System { is_error, message } => {
            let icon = if *is_error { "⚠" } else { "ℹ" };
            let line = format!("{} {icon} {message}", item.time);
            for seg in wrap_to_width(&line, max_width) {
                if use_color {
                    if *is_error {
                        out.push(seg.yellow().to_string());
                    } else {
                        out.push(seg.with(BILI_CYAN).to_string());
                    }
                } else {
                    out.push(seg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_window_tracks_cjk_cursor_cleanly() {
        let chars: Vec<char> = "这是一条非常长的中文弹幕输入测试文本".chars().collect();
        let (vis, col) = slice_input_window(&chars, chars.len(), 16);
        assert!(display_width(&vis) <= 16);
        assert!(col <= 16);
    }

    #[test]
    fn mention_directory_prioritizes_active_users_over_enter_and_deduplicates() {
        let mut dir = MentionDirectory::new(100, 999);
        dir.record(100, "Anchor", MentionPriority::Active, "主播", None);
        dir.record(201, "EnterOld", MentionPriority::Enter, "进房", None);
        dir.record(
            202,
            "Speaker1",
            MentionPriority::Active,
            "弹幕",
            Some("dm-1".into()),
        );
        dir.record(203, "EnterNew", MentionPriority::Enter, "进房", None);
        // Self UID should be ignored
        dir.record(999, "Myself", MentionPriority::Active, "弹幕", None);
        // Re-entry must not downgrade an active speaker
        dir.record(202, "Speaker1", MentionPriority::Enter, "进房", None);
        // EnterOld later sends a gift -> promoted to Active and moved to top
        dir.record(201, "EnterOld", MentionPriority::Active, "礼物", None);

        let all = dir.query("");
        let names: Vec<&str> = all.iter().map(|c| c.uname.as_str()).collect();
        assert_eq!(names, vec!["EnterOld", "Speaker1", "Anchor", "EnterNew"]);
        assert_eq!(all[0].tag, "礼物");
        assert_eq!(all[1].last_dmid.as_deref(), Some("dm-1"));
        assert_eq!(all[3].priority, MentionPriority::Enter);

        // Filtering prefers prefix matches and also supports UID lookup
        let filtered = dir.query("ent");
        let f_names: Vec<&str> = filtered.iter().map(|c| c.uname.as_str()).collect();
        assert_eq!(f_names, vec!["EnterOld", "EnterNew"]);

        let by_uid = dir.query("202");
        assert_eq!(by_uid.len(), 1);
        assert_eq!(by_uid[0].uname, "Speaker1");
    }

    #[test]
    fn accept_mention_sets_native_reply_or_falls_back_to_plain_text() {
        let mut picker = Some(MentionPicker {
            at_idx: 0,
            selected: 0,
        });
        let mut reply_target = None;
        let mut input: Vec<char> = "@Hop".chars().collect();
        let mut cursor = input.len();

        let native_cand = MentionCandidate {
            uid: 12345,
            uname: "Hope2kz".to_string(),
            priority: MentionPriority::Active,
            tag: "弹幕",
            is_anchor: false,
            last_dmid: Some("dmid-42".to_string()),
            last_seq: 1,
        };
        accept_mention_candidate(
            &native_cand,
            &mut picker,
            &mut reply_target,
            &mut input,
            &mut cursor,
        );
        assert!(picker.is_none());
        assert!(input.is_empty());
        assert_eq!(cursor, 0);
        assert_eq!(
            reply_target,
            Some(ReplyTarget {
                uid: 12345,
                uname: "Hope2kz".to_string(),
                dmid: Some("dmid-42".to_string()),
            })
        );

        // Fallback when UID is 0
        let mut picker2 = Some(MentionPicker {
            at_idx: 3,
            selected: 0,
        });
        let mut reply2 = None;
        let mut input2: Vec<char> = "你好 @匿名".chars().collect();
        let mut cursor2 = input2.len();
        let fallback_cand = MentionCandidate {
            uid: 0,
            uname: "匿名观众".to_string(),
            priority: MentionPriority::Enter,
            tag: "进房",
            is_anchor: false,
            last_dmid: None,
            last_seq: 2,
        };
        accept_mention_candidate(
            &fallback_cand,
            &mut picker2,
            &mut reply2,
            &mut input2,
            &mut cursor2,
        );
        assert!(reply2.is_none());
        let text: String = input2.iter().collect();
        assert_eq!(text, "你好 @匿名观众 ");
        assert_eq!(cursor2, input2.len());
    }

    #[test]
    fn render_feed_shows_reply_target_and_self_mention_badge() {
        let item = FeedItem {
            id: 1,
            time: "12:00:00".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 1001,
                uname: "Hope2kz".to_string(),
                text: "你好呀".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: Some("dm-1".to_string()),
                reply_mid: Some(777),
                reply_uname: Some("QwerProg".to_string()),
                mentions_self: true,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        let mut lines = Vec::new();
        render_feed_item_lines(&item, 80, false, &mut lines);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("[提及我]"));
        assert!(lines[0].contains("@QwerProg"));
        assert!(lines[0].contains("你好呀"));
    }

    #[test]
    fn build_help_modal_lines_aligns_every_row_to_exact_width() {
        let inner_w = 68usize;
        let lines = build_help_modal_lines(inner_w, false);
        assert!(lines.len() >= 18);
        assert!(lines.iter().any(|l| l.contains("@ 提及与回复")));
        assert!(lines.iter().any(|l| l.contains("Emacs 行编辑与历史")));
        assert!(lines.iter().any(|l| l.contains("弹幕翻屏与控制")));
        for line in &lines {
            assert_eq!(display_width(line), inner_w, "line width mismatch: {line:?}");
        }
    }

    #[test]
    fn ctrl_p_n_steps_over_replyable_feed_items_and_r_builds_reply() {
        let mut feed = VecDeque::new();
        let mut next_id = 1u64;
        let mut unread = 0usize;
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:01".into(),
            FeedItemKind::Danmaku {
                uid: 101,
                uname: "Alice".into(),
                text: "第一句".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: Some("dm-alice".into()),
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:02".into(),
            FeedItemKind::System {
                is_error: false,
                message: "系统消息应跳过".into(),
            },
            false,
            &mut unread,
        );
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:03".into(),
            FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".into(),
                text: "自己发的应跳过".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:04".into(),
            FeedItemKind::Danmaku {
                uid: 202,
                uname: "Bob".into(),
                text: "第二句".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: Some("dm-bob".into()),
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );

        let mut sel = None;
        // Ctrl+P -> selects Bob (newest replyable)
        let t1 = step_feed_selection(&feed, &mut sel, true, true, 999, None).unwrap();
        assert_eq!(t1.uid, 202);
        assert_eq!(t1.uname, "Bob");
        assert_eq!(t1.dmid.as_deref(), Some("dm-bob"));

        // Ctrl+P again -> skips self & system, selects Alice
        let t2 = step_feed_selection(&feed, &mut sel, true, true, 999, None).unwrap();
        assert_eq!(t2.uid, 101);
        assert_eq!(t2.uname, "Alice");
        assert_eq!(t2.dmid.as_deref(), Some("dm-alice"));

        // Apply reply from selected comment
        let mut reply_target = None;
        let mut input: Vec<char> = "收到".chars().collect();
        let mut cursor = input.len();
        apply_reply_target(t2, &mut reply_target, &mut input, &mut cursor);
        assert_eq!(
            reply_target,
            Some(ReplyTarget {
                uid: 101,
                uname: "Alice".into(),
                dmid: Some("dm-alice".into()),
            })
        );
        assert_eq!(input.iter().collect::<String>(), "收到");

        // Ctrl+N back to Bob, then Ctrl+N past newest exits selection
        let t3 = step_feed_selection(&feed, &mut sel, false, true, 999, None).unwrap();
        assert_eq!(t3.uname, "Bob");
        assert!(step_feed_selection(&feed, &mut sel, false, true, 999, None).is_none());
        assert!(sel.is_none());
    }

    #[test]
    fn emacs_word_motion_and_forward_kill_work_on_mixed_text() {
        let mut chars: Vec<char> = "hello  world 你好".chars().collect();
        assert_eq!(backward_word_idx(&chars, chars.len()), 13);
        assert_eq!(backward_word_idx(&chars, 13), 7);
        assert_eq!(backward_word_idx(&chars, 7), 0);
        assert_eq!(forward_word_idx(&chars, 0), 5);
        assert_eq!(forward_word_idx(&chars, 5), 12);

        assert!(kill_word_forward(&mut chars, 5));
        assert_eq!(chars.iter().collect::<String>(), "hello 你好");
    }

    #[test]
    fn input_history_navigates_and_preserves_draft_like_shell() {
        let mut hist = InputHistory::default();
        hist.push("第一条弹幕");
        hist.push("第一条弹幕"); // consecutive duplicate ignored
        hist.push("/点歌 稻香");
        hist.push("第二条弹幕");

        let mut input: Vec<char> = "未发草稿".chars().collect();
        let mut cursor = input.len();

        assert!(hist.prev(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "第二条弹幕");
        assert_eq!(cursor, 5);

        assert!(hist.prev(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "/点歌 稻香");

        assert!(hist.prev(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "第一条弹幕");

        // Already at oldest entry
        assert!(!hist.prev(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "第一条弹幕");

        // Step forward back to draft
        assert!(hist.next(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "/点歌 稻香");
        assert!(hist.next(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "第二条弹幕");
        assert!(hist.next(&mut input, &mut cursor));
        assert_eq!(input.iter().collect::<String>(), "未发草稿");
        assert!(!hist.next(&mut input, &mut cursor));
    }

    #[test]
    fn help_shortcut_matches_ctrl_shift_question_and_fallbacks() {
        assert!(is_help_shortcut(
            KeyCode::Char('?'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ));
        assert!(is_help_shortcut(KeyCode::Char('?'), KeyModifiers::CONTROL));
        assert!(is_help_shortcut(
            KeyCode::Char('/'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ));
        assert!(is_help_shortcut(KeyCode::Char('/'), KeyModifiers::CONTROL));
        assert!(is_help_shortcut(KeyCode::Char('7'), KeyModifiers::CONTROL));

        assert!(!is_help_shortcut(KeyCode::F(1), KeyModifiers::NONE));
        assert!(!is_help_shortcut(KeyCode::Char('?'), KeyModifiers::SHIFT));
        assert!(!is_help_shortcut(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(!is_help_shortcut(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(!is_help_shortcut(KeyCode::Char('7'), KeyModifiers::NONE));
        assert!(!is_help_shortcut(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(!is_help_shortcut(
            KeyCode::Char('?'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        ));
    }

    #[test]
    fn alt_less_greater_supports_kitty_disambiguate_and_standard_forms() {
        // Standard terminals send '<' / '>' with ALT (or ALT|SHIFT)
        assert!(is_alt_less(KeyCode::Char('<'), KeyModifiers::ALT));
        assert!(is_alt_less(
            KeyCode::Char('<'),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        ));
        assert!(is_alt_greater(KeyCode::Char('>'), KeyModifiers::ALT));
        assert!(is_alt_greater(
            KeyCode::Char('>'),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        ));

        // Kitty / Ghostty / WezTerm / Foot / Alacritty under DISAMBIGUATE_ESCAPE_CODES
        assert!(is_alt_less(
            KeyCode::Char(','),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        ));
        assert!(is_alt_greater(
            KeyCode::Char('.'),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        ));

        // Plain Alt+, / Alt+. without SHIFT must NOT trigger top/bottom jump
        assert!(!is_alt_less(KeyCode::Char(','), KeyModifiers::ALT));
        assert!(!is_alt_greater(KeyCode::Char('.'), KeyModifiers::ALT));
        // Ctrl+Alt combos must NOT match
        assert!(!is_alt_less(
            KeyCode::Char('<'),
            KeyModifiers::ALT | KeyModifiers::CONTROL
        ));
        assert!(!is_alt_greater(
            KeyCode::Char('.'),
            KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::CONTROL
        ));
    }

    #[test]
    fn ctrl_and_alt_char_helpers_are_case_insensitive_and_mutually_exclusive() {
        assert!(is_ctrl_char(KeyCode::Char('p'), KeyModifiers::CONTROL, 'p'));
        assert!(is_ctrl_char(
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            'p'
        ));
        assert!(!is_ctrl_char(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            'p'
        ));
        assert!(is_alt_char(KeyCode::Char('v'), KeyModifiers::ALT, 'v'));
        assert!(is_alt_char(
            KeyCode::Char('V'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
            'v'
        ));
        assert!(!is_alt_char(
            KeyCode::Char('v'),
            KeyModifiers::ALT | KeyModifiers::CONTROL,
            'v'
        ));
    }

    #[test]
    fn viewport_layout_prevents_zero_scroll_banner_and_resets_unread() {
        // Scrolled up with unread messages, then selecting the newest item at the bottom
        let mut scroll_offset = 5usize;
        let mut unread_below = 7usize;
        let layout = compute_viewport_layout(30, 10, Some((28, 30)), &mut scroll_offset, &mut unread_below);
        assert_eq!(scroll_offset, 0);
        assert_eq!(unread_below, 0);
        assert!(!layout.show_banner, "must never show '上移 0 行' banner");
        assert_eq!(layout.visible_slots, 10);
        assert_eq!((layout.start_idx, layout.end_idx), (20, 30));

        // When everything fits in viewport, scroll and unread are cleared
        let mut scroll2 = 4usize;
        let mut unread2 = 3usize;
        let layout2 = compute_viewport_layout(8, 10, None, &mut scroll2, &mut unread2);
        assert_eq!(scroll2, 0);
        assert_eq!(unread2, 0);
        assert!(!layout2.show_banner);
        assert_eq!((layout2.start_idx, layout2.end_idx), (0, 8));
    }

    #[test]
    fn viewport_layout_has_no_one_row_jitter_and_is_idempotent_across_frames() {
        // Crossing viewport top from scroll_offset == 0 must settle in a single frame
        let mut scroll_offset = 0usize;
        let mut unread_below = 0usize;
        // total=20, viewport=10 -> bottom viewport is [10..20]; selecting (9, 10) crosses top
        let frame1 = compute_viewport_layout(20, 10, Some((9, 10)), &mut scroll_offset, &mut unread_below);
        assert!(frame1.show_banner);
        assert_eq!(frame1.visible_slots, 9);
        assert_eq!(frame1.start_idx, 9);
        assert_eq!(frame1.end_idx, 18);
        assert_eq!(scroll_offset, 2);

        let scroll_after_frame1 = scroll_offset;
        let frame2 = compute_viewport_layout(20, 10, Some((9, 10)), &mut scroll_offset, &mut unread_below);
        assert_eq!(frame2, frame1, "second frame must not jitter by 1 row");
        assert_eq!(scroll_offset, scroll_after_frame1);

        // Exhaustive idempotency check across viewport sizes, scroll positions, and selection ranges
        for total in [1usize, 5, 10, 20] {
            for vh in [1usize, 2, 5, 10] {
                for init_scroll in [0usize, 1, 3, 15, usize::MAX] {
                    let ranges: Vec<Option<(usize, usize)>> = vec![
                        None,
                        Some((0, 1.min(total))),
                        Some((0, total)),
                        Some((total / 2, (total / 2 + 2).min(total))),
                        Some((total.saturating_sub(1), total)),
                    ];
                    for sel in ranges {
                        let mut off = init_scroll;
                        let mut unread = 4usize;
                        let l1 = compute_viewport_layout(total, vh, sel, &mut off, &mut unread);
                        if off == 0 {
                            assert!(!l1.show_banner);
                            assert_eq!(unread, 0);
                        }
                        let off_after_1 = off;
                        let unread_after_1 = unread;
                        let l2 = compute_viewport_layout(total, vh, sel, &mut off, &mut unread);
                        assert_eq!(
                            (l2, off, unread),
                            (l1, off_after_1, unread_after_1),
                            "not idempotent for total={total}, vh={vh}, init_scroll={init_scroll}, sel={sel:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn viewport_layout_stabilizes_oversized_selected_comment_without_oscillation() {
        // Single selected item spans 12 visual lines inside a 6-row viewport
        let mut scroll_offset = 4usize;
        let mut unread_below = 2usize;
        let f1 = compute_viewport_layout(30, 6, Some((8, 20)), &mut scroll_offset, &mut unread_below);
        assert_eq!(f1.start_idx, 8, "oversized comment must align to top (sel_start)");
        let off1 = scroll_offset;

        let f2 = compute_viewport_layout(30, 6, Some((8, 20)), &mut scroll_offset, &mut unread_below);
        assert_eq!(f2, f1);
        assert_eq!(scroll_offset, off1);

        let f3 = compute_viewport_layout(30, 6, Some((8, 20)), &mut scroll_offset, &mut unread_below);
        assert_eq!(f3, f1);
        assert_eq!(scroll_offset, off1);
    }

    #[test]
    fn scrolled_up_ctrl_p_and_ctrl_n_start_selection_inside_visible_viewport() {
        let mut feed = VecDeque::new();
        let mut next_id = 1u64;
        let mut unread = 0usize;
        for i in 1..=8i64 {
            push_feed(
                &mut feed,
                &mut next_id,
                format!("12:00:0{i}"),
                FeedItemKind::Danmaku {
                    uid: 100 + i,
                    uname: format!("User{i}"),
                    text: format!("msg {i}"),
                    medal: None,
                    guard_level: 0,
                    is_admin: false,
                    is_self: false,
                    color_rgb: 0xFFFFFF,
                    dmid: Some(format!("dm-{i}")),
                    reply_mid: None,
                    reply_uname: None,
                    mentions_self: false,
                    emotes: HashMap::new(),
                    sticker_url: None,
                },
                false,
                &mut unread,
            );
        }

        // Suppose user scrolled up so only items 3..=5 are visible
        let mut sel = None;
        let t_up = step_feed_selection(&feed, &mut sel, true, true, 999, Some((3, 5))).unwrap();
        assert_eq!(t_up.uname, "User5", "Ctrl+P while scrolled up starts at bottom of visible viewport");
        assert_eq!(sel, Some(5));

        let mut sel2 = None;
        let t_down = step_feed_selection(&feed, &mut sel2, false, true, 999, Some((3, 5))).unwrap();
        assert_eq!(t_down.uname, "User3", "Ctrl+N while scrolled up starts at top of visible viewport");
        assert_eq!(sel2, Some(3));
    }

    #[test]
    fn switching_to_uid_zero_clears_stale_reply_target_in_picker_and_reply() {
        let old_target = ReplyTarget {
            uid: 101,
            uname: "Alice".to_string(),
            dmid: Some("dm-101".to_string()),
        };

        // 1. accept_mention_candidate with uid == 0 must clear stale reply_target
        let mut reply_target = Some(old_target.clone());
        let mut picker = Some(MentionPicker {
            at_idx: 0,
            selected: 0,
        });
        let mut input: Vec<char> = "@匿名".chars().collect();
        let mut cursor = input.len();
        let uid0_cand = MentionCandidate {
            uid: 0,
            uname: "匿名用户".to_string(),
            priority: MentionPriority::Enter,
            tag: "进房",
            is_anchor: false,
            last_dmid: None,
            last_seq: 1,
        };
        accept_mention_candidate(
            &uid0_cand,
            &mut picker,
            &mut reply_target,
            &mut input,
            &mut cursor,
        );
        assert!(reply_target.is_none());
        assert_eq!(input.iter().collect::<String>(), "@匿名用户 ");

        // 2. apply_reply_target with uid == 0 must also clear stale reply_target
        let mut reply_target2 = Some(old_target);
        let mut input2: Vec<char> = "你好".chars().collect();
        let mut cursor2 = input2.len();
        apply_reply_target(
            ReplyTarget {
                uid: 0,
                uname: "匿名二号".to_string(),
                dmid: None,
            },
            &mut reply_target2,
            &mut input2,
            &mut cursor2,
        );
        assert!(reply_target2.is_none());
        assert_eq!(input2.iter().collect::<String>(), "@匿名二号 你好");
    }

    #[test]
    fn mention_picker_zero_match_enter_closes_without_sending_and_whitespace_behaves() {
        let mut dir = MentionDirectory::new(100, 999);
        dir.record(101, "Alice", MentionPriority::Active, "弹幕", None);
        dir.record(102, "Bob", MentionPriority::Active, "弹幕", None);

        // MentionDirectory::query(" ") must NOT match all users
        assert!(dir.query(" ").is_empty());

        // Typing space right after '@' ("@ ") closes the picker immediately
        let mut picker = Some(MentionPicker {
            at_idx: 0,
            selected: 0,
        });
        let input_space: Vec<char> = "@ ".chars().collect();
        let (_, cands_space) =
            sync_mention_picker(&mut picker, &input_space, input_space.len(), &dir);
        assert!(picker.is_none());
        assert!(cands_space.is_empty());

        // Typing whitespace after a non-matching query ("@Alice hello") closes picker instead of sticking
        let mut picker2 = Some(MentionPicker {
            at_idx: 0,
            selected: 0,
        });
        let input_after: Vec<char> = "@Alice hello".chars().collect();
        let (_, cands_after) =
            sync_mention_picker(&mut picker2, &input_after, input_after.len(), &dir);
        assert!(picker2.is_none());
        assert!(cands_after.is_empty());

        // 0-match Enter consumes Enter and closes picker WITHOUT clearing or sending input
        let mut picker3 = Some(MentionPicker {
            at_idx: 0,
            selected: 0,
        });
        let mut reply_target = None;
        let mut input3: Vec<char> = "@NoSuchUser".chars().collect();
        let mut cursor3 = input3.len();
        let mut hist = InputHistory::default();
        let consumed = handle_mention_picker_enter(
            &mut picker3,
            &mut reply_target,
            &mut input3,
            &mut cursor3,
            &dir,
            &mut hist,
        );
        assert!(consumed, "0-match Enter must be consumed so incomplete @query is not sent");
        assert!(picker3.is_none());
        assert_eq!(input3.iter().collect::<String>(), "@NoSuchUser");

        // Pressing Enter a second time when picker is closed is NOT consumed (allows intentional send)
        let consumed_again = handle_mention_picker_enter(
            &mut picker3,
            &mut reply_target,
            &mut input3,
            &mut cursor3,
            &dir,
            &mut hist,
        );
        assert!(!consumed_again);
    }

    #[test]
    fn render_danmaku_never_exceeds_max_width_even_with_very_long_prefix() {
        use crate::ui::components::display_width_ansi;

        let item = FeedItem {
            id: 1,
            time: "12:34:56".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 1001,
                uname: "一个非常非常非常长的B站观众昵称测试名".to_string(),
                text: "这是一条在80列终端下带有超长勋章与回复前缀的弹幕内容，必须严格不超宽".to_string(),
                medal: Some(("超级无敌粉丝牌".to_string(), 35)),
                guard_level: 1,
                is_admin: true,
                is_self: false,
                color_rgb: 0x00A1D6,
                dmid: Some("dm-long".to_string()),
                reply_mid: Some(2002),
                reply_uname: Some("另一个同样很长的被回复用户名".to_string()),
                mentions_self: true,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };

        for &max_w in &[77usize, 50, 32, 20] {
            let mut plain_lines = Vec::new();
            render_feed_item_lines(&item, max_w, false, &mut plain_lines);
            assert!(plain_lines.len() >= 2);
            for line in &plain_lines {
                assert!(
                    display_width(line) <= max_w,
                    "plain line exceeded max_width={max_w}: width={}, line={line:?}",
                    display_width(line)
                );
            }

            let mut colored_lines = Vec::new();
            render_feed_item_lines(&item, max_w, true, &mut colored_lines);
            assert!(colored_lines.len() >= 2);
            for line in &colored_lines {
                assert!(
                    display_width_ansi(line) <= max_w,
                    "colored line exceeded max_width={max_w}: width={}, line={line:?}",
                    display_width_ansi(line)
                );
            }
        }
    }

    #[test]
    fn render_self_danmaku_avoids_duplicate_wo_label() {
        let local_item = FeedItem {
            id: 1,
            time: "12:00:00".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 999,
                uname: String::new(),
                text: "测试弹幕".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        let mut lines = Vec::new();
        render_feed_item_lines(&local_item, 80, false, &mut lines);
        assert_eq!(lines, vec!["12:00:00 [我]: 测试弹幕"]);

        // Legacy uname="我" also avoids duplicate "[我] 我:"
        let legacy_item = FeedItem {
            id: 2,
            time: "12:00:01".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".to_string(),
                text: "再来一条".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        let mut legacy_lines = Vec::new();
        render_feed_item_lines(&legacy_item, 80, false, &mut legacy_lines);
        assert_eq!(legacy_lines, vec!["12:00:01 [我]: 再来一条"]);
    }

    #[test]
    fn self_echo_tracker_deduplicates_both_http_first_and_ws_first_orderings() {
        let t0 = Instant::now();
        let mut tracker = SelfEchoTracker::default();

        // Case 1: WS broadcast arrives BEFORE HTTP SendDone (race condition)
        tracker.on_send_start(1, "hello".to_string(), t0);
        assert!(
            tracker.on_ws_self_danmaku("hello", t0 + Duration::from_millis(50)),
            "WS broadcast arriving first should be displayed"
        );
        assert!(
            !tracker.on_http_done(1, t0 + Duration::from_millis(120)),
            "late HTTP SendDone must be suppressed after WS already displayed it"
        );

        // Case 2: HTTP SendDone arrives BEFORE WS broadcast
        tracker.on_send_start(2, "world".to_string(), t0 + Duration::from_millis(200));
        assert!(
            tracker.on_http_done(2, t0 + Duration::from_millis(260)),
            "HTTP SendDone arriving first should display local echo"
        );
        assert!(
            !tracker.on_ws_self_danmaku("world", t0 + Duration::from_millis(320)),
            "subsequent WS broadcast must be suppressed"
        );

        // Case 3: HTTP error cleans up pending entry so a later external self-message is still shown
        tracker.on_send_start(3, "retry".to_string(), t0 + Duration::from_millis(400));
        tracker.on_http_err(3);
        assert!(tracker.on_ws_self_danmaku("retry", t0 + Duration::from_millis(450)));

        // Case 4: Two identical rapid messages produce exactly 2 displays across mixed orderings
        tracker.on_send_start(4, "666".to_string(), t0 + Duration::from_millis(500));
        tracker.on_send_start(5, "666".to_string(), t0 + Duration::from_millis(510));
        let mut shown = 0usize;
        if tracker.on_http_done(5, t0 + Duration::from_millis(550)) {
            shown += 1;
        }
        if tracker.on_ws_self_danmaku("666", t0 + Duration::from_millis(560)) {
            shown += 1;
        }
        if tracker.on_ws_self_danmaku("666", t0 + Duration::from_millis(580)) {
            shown += 1;
        }
        if tracker.on_http_done(4, t0 + Duration::from_millis(600)) {
            shown += 1;
        }
        assert_eq!(shown, 2);
    }

    #[test]
    fn mention_picker_row_preserves_tag_in_no_color_and_color_modes() {
        use crate::ui::components::display_width_ansi;

        let cand = MentionCandidate {
            uid: 123456789,
            uname: "一个非常非常非常长到会被截断的观众名字".to_string(),
            priority: MentionPriority::Active,
            tag: "主播",
            is_anchor: true,
            last_dmid: None,
            last_seq: 1,
        };

        let row_inner = 40usize;
        let plain_row = format_mention_picker_row(&cand, true, row_inner, false);
        assert!(plain_row.contains("[主播]"), "no-color row must preserve [tag]: {plain_row}");
        assert!(plain_row.contains("UID:123456789"));
        assert_eq!(display_width(&plain_row), row_inner + 4); // "│ " + inner + " │"

        let colored_row = format_mention_picker_row(&cand, true, row_inner, true);
        assert!(colored_row.contains("[主播]"));
        assert_eq!(display_width_ansi(&colored_row), row_inner + 4);
    }

    #[test]
    fn reply_info_filters_anonymous_placeholder_audience() {
        let anon_dm = FeedItem {
            id: 1,
            time: "12:00:00".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 0,
                uname: "观众".to_string(),
                text: "hi".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        assert!(anon_dm.reply_info(999).is_none());

        let anon_gift = FeedItem {
            id: 2,
            time: "12:00:01".to_string(),
            kind: FeedItemKind::Gift {
                uid: 0,
                uname: "观众".to_string(),
                action: "投喂".to_string(),
                gift_name: "辣条".to_string(),
                num: 1,
            },
        };
        assert!(anon_gift.reply_info(999).is_none());

        // Real user whose nickname happens to be "观众" WITH uid > 0 is still allowed
        let real_dm = FeedItem {
            id: 3,
            time: "12:00:02".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 555,
                uname: "观众".to_string(),
                text: "hi".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        assert!(real_dm.reply_info(999).is_some());
    }

    #[test]
    fn viewport_layout_lands_at_bottom_for_full_viewport_tall_newest_comment() {
        // total=20, vh=6 (banner_slots=5): newest comment spans [14..20] (exact viewport height).
        // Stepping down from scroll_offset=3 must drop to scroll_offset=0 with no banner clipping line 19.
        let mut scroll_offset = 3usize;
        let mut unread_below = 2usize;
        let f1 = compute_viewport_layout(20, 6, Some((14, 20)), &mut scroll_offset, &mut unread_below);
        assert_eq!(scroll_offset, 0);
        assert_eq!(unread_below, 0);
        assert!(!f1.show_banner);
        assert_eq!((f1.start_idx, f1.end_idx), (14, 20));
        assert_eq!(f1.visible_slots, 6);

        let f2 = compute_viewport_layout(20, 6, Some((14, 20)), &mut scroll_offset, &mut unread_below);
        assert_eq!(f2, f1);
        assert_eq!(scroll_offset, 0);
    }

    #[test]
    fn self_echo_tracker_handles_failed_sibling_and_slow_http_without_duplicates() {
        let t0 = Instant::now();
        let mut tracker = SelfEchoTracker::default();

        // Case A: Two identical rapid sends; WS for #2 arrives before SendErr(1) and SendDone(2)
        tracker.on_send_start(1, "666".to_string(), t0);
        tracker.on_send_start(2, "666".to_string(), t0 + Duration::from_millis(10));
        let mut shown = 0usize;
        if tracker.on_ws_self_danmaku("666", t0 + Duration::from_millis(50)) {
            shown += 1;
        }
        tracker.on_http_err(1);
        if tracker.on_http_done(2, t0 + Duration::from_millis(120)) {
            shown += 1;
        }
        assert_eq!(
            shown, 1,
            "failed sibling must transfer ws_seen so succeeded send #2 does not duplicate"
        );

        // Case B: Fast WS broadcast followed by slow HTTP response (> 8s, e.g., 12s)
        tracker.on_send_start(3, "slow-http".to_string(), t0 + Duration::from_secs(1));
        assert!(
            tracker.on_ws_self_danmaku("slow-http", t0 + Duration::from_secs(1) + Duration::from_millis(80))
        );
        assert!(
            !tracker.on_http_done(3, t0 + Duration::from_secs(13)),
            "slow in-flight HTTP response after WS broadcast must still be deduplicated"
        );
    }

    #[test]
    fn scrolled_up_viewport_with_only_non_replyable_items_falls_back_cleanly() {
        let mut feed = VecDeque::new();
        let mut next_id = 1u64;
        let mut unread = 0usize;
        // id 1: replyable Alice
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:01".into(),
            FeedItemKind::Danmaku {
                uid: 101,
                uname: "Alice".into(),
                text: "above".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        // ids 2..=3: non-replyable System + self Danmaku inside visible viewport
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:02".into(),
            FeedItemKind::System {
                is_error: false,
                message: "sys".into(),
            },
            false,
            &mut unread,
        );
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:03".into(),
            FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".into(),
                text: "self".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        // id 4: replyable Bob below viewport
        push_feed(
            &mut feed,
            &mut next_id,
            "12:00:04".into(),
            FeedItemKind::Danmaku {
                uid: 202,
                uname: "Bob".into(),
                text: "below".into(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );

        let mut sel_up = None;
        let t_up = step_feed_selection(&feed, &mut sel_up, true, true, 999, Some((2, 3))).unwrap();
        assert_eq!(t_up.uname, "Alice");
        assert_eq!(sel_up, Some(1));

        let mut sel_down = None;
        let t_down = step_feed_selection(&feed, &mut sel_down, false, true, 999, Some((2, 3))).unwrap();
        assert_eq!(t_down.uname, "Bob");
        assert_eq!(sel_down, Some(4));
    }

    #[test]
    fn live_chat_and_follow_render_inline_emotes_with_sixel_reserve_and_width_bounds() {
        use crate::ui::components::display_width_ansi;
        use crate::ui::emote::encode::tests::make_test_png;
        use crate::ui::emote::{CellPixelSize, EmoteProtocol, EmoteStore, SIXEL_LINE_RESERVE};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        ));
        let doge_url = "https://example.com/doge.png";
        let sticker_url = "https://example.com/zan.png";
        store.seed_raw_png(doge_url, &make_test_png(32, 32));
        store.seed_raw_png(sticker_url, &make_test_png(48, 48));
        store.seed_fallback_index(HashMap::from([(
            "[doge]".to_string(),
            doge_url.to_string(),
        )]));
        assert!(store.prefetch_urls([doge_url, sticker_url]));
        let sixel_renderer = EmoteRenderer::with_store(store);

        let emotes = HashMap::from([("[doge]".to_string(), doge_url.to_string())]);
        let item = FeedItem {
            id: 1,
            time: "12:00:00".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 1001,
                uname: "小明".to_string(),
                text: "太强了[doge]真好玩[doge]大家快来看".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: emotes.clone(),
                sticker_url: None,
            },
        };

        // 在窄宽度 26 列下换行，每行视觉宽度必须严格 <= 26，且表情不跨行撕裂
        let mut tui_lines = Vec::new();
        render_feed_item_lines_with_emotes(&item, 26, false, &sixel_renderer, &mut tui_lines);
        assert!(tui_lines.len() >= 2);
        for line in &tui_lines {
            assert!(
                display_width_ansi(line) <= 26,
                "live chat emote line exceeded width 26: w={}, line={line:?}",
                display_width_ansi(line)
            );
            // TUI 备用屏中不额外输出滚动预留 \n\x1b[1A
            assert!(!line.contains(SIXEL_LINE_RESERVE));
        }
        assert!(
            tui_lines
                .iter()
                .any(|l| l.contains("\x1b[s\x1b[8m🐶\x1b[28m\x1b[u\x1bP0;1;0q"))
        );

        // 滚动流模式 (-f) 含 Sixel 表情的行必须前置 \n\x1b[1A
        let ev = LiveEvent::Danmaku {
            time: "12:00:00".to_string(),
            uid: 1001,
            uname: "小明".to_string(),
            text: "哈哈[doge]".to_string(),
            medal: None,
            guard_level: 0,
            is_admin: false,
            color_rgb: 0xFFFFFF,
            is_self: false,
            dmid: None,
            reply_mid: None,
            reply_uname: None,
            emotes: emotes.clone(),
            sticker_url: None,
        };
        let follow_sixel =
            format_follow_line_with_emotes_width(&ev, false, &sixel_renderer, 80).unwrap();
        assert!(follow_sixel.starts_with(SIXEL_LINE_RESERVE));
        assert!(follow_sixel.contains("哈哈\x1b[s\x1b[8m🐶\x1b[28m\x1b[u\x1bP0;1;0q"));
        assert!(follow_sixel.ends_with("\x1b\\\x1b[u\x1b[2C"));

        // 窄终端下 -f 模式必须按显示宽度折行，且每条含 Sixel 的物理行都各自带 \n\x1b[1A 预留、不超出宽度
        let long_ev = LiveEvent::Danmaku {
            time: "12:00:00".to_string(),
            uid: 1001,
            uname: "小明".to_string(),
            text: "太强了[doge]真好玩[doge]大家快来看".to_string(),
            medal: None,
            guard_level: 0,
            is_admin: false,
            color_rgb: 0xFFFFFF,
            is_self: false,
            dmid: None,
            reply_mid: None,
            reply_uname: None,
            emotes,
            sticker_url: None,
        };
        let wrapped_follow =
            format_follow_line_with_emotes_width(&long_ev, false, &sixel_renderer, 28).unwrap();
        let phys_lines: Vec<&str> = wrapped_follow.split('\n').collect();
        // 每条包含 Sixel 的行前都有独立的 SIXEL_LINE_RESERVE
        let sixel_phys_count = wrapped_follow.matches("\x1b[1A").count();
        assert!(
            sixel_phys_count >= 2,
            "expected >=2 wrapped sixel lines with own reserve: {wrapped_follow:?}"
        );
        for line in phys_lines {
            let clean = line.strip_prefix("\x1b[1A").unwrap_or(line);
            assert!(
                display_width_ansi(clean) <= 28,
                "follow wrapped sixel line exceeded width 28: w={}, line={clean:?}",
                display_width_ansi(clean)
            );
        }

        // 多行 CRLF SuperChat 中第 2 行含 Sixel 也必须独立前置 \n\x1b[1A，且不得保留原始 \r
        let sc_ev = LiveEvent::SuperChat {
            time: "12:00:00".to_string(),
            uid: 1001,
            uname: "老板".to_string(),
            price: 30,
            text: "第一行纯文字\r\n第二行[doge]".to_string(),
        };
        let sc_out =
            format_follow_line_with_emotes_width(&sc_ev, false, &sixel_renderer, 80).unwrap();
        assert!(!sc_out.contains('\r'));
        assert!(sc_out.contains(&format!("\n{SIXEL_LINE_RESERVE}")));

        // 禁用渲染器（管道/Plain）绝不输出任何转义字符
        let follow_plain =
            format_follow_line_with_emotes(&ev, false, &EmoteRenderer::disabled()).unwrap();
        assert_eq!(follow_plain, "  12:00:00 小明: 哈哈[doge]");
        assert!(!follow_plain.contains('\x1b'));
    }

    #[test]
    fn non_inline_mode_renders_sticker_only_danmaku_and_skips_empty_plain_body() {
        use crate::ui::components::display_width_ansi;
        use crate::ui::emote::encode::tests::make_test_png;
        use crate::ui::emote::{CellPixelSize, EmoteProtocol, EmoteStore};

        let dir = tempfile::tempdir().unwrap();
        let sticker_url = "https://example.com/room_sticker.png";
        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        ));
        store.seed_raw_png(sticker_url, &make_test_png(48, 48));
        assert!(store.prefetch_urls([sticker_url]));
        let sixel_renderer = EmoteRenderer::with_store(store);

        let text_renderer = EmoteRenderer::with_store(Arc::new(EmoteStore::new(
            None,
            EmoteProtocol::Text,
            CellPixelSize::default(),
            false,
        )));

        // 超长前缀 + 窄宽度 28 强制触发 inline_mode == false，纯贴纸弹幕 text 为空
        let sticker_item = FeedItem {
            id: 10,
            time: "12:00:00".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 1001,
                uname: "非常非常长的前缀观众昵称".to_string(),
                text: String::new(),
                medal: Some(("粉丝牌名称".to_string(), 25)),
                guard_level: 3,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: Some(sticker_url.to_string()),
            },
        };

        // 0. Sixel 图形模式但贴纸尚未进入内存缓存：非内联换行后第 2 行应先降级渲染 [表情]，不漏绘
        let uncached_store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        ));
        let uncached_sixel = EmoteRenderer::with_store(uncached_store);
        let mut uncached_lines = Vec::new();
        render_feed_item_lines_with_emotes(
            &sticker_item,
            28,
            true,
            &uncached_sixel,
            &mut uncached_lines,
        );
        assert_eq!(uncached_lines.len(), 2);
        assert!(uncached_lines[1].contains("[表情]"));
        for line in &uncached_lines {
            assert!(display_width_ansi(line) <= 28);
        }

        // 1. Sixel 图形模式（无色与彩色）：非内联换行后第 2 行必须渲染缩进贴纸图形且不超宽
        for use_color in [false, true] {
            let mut sixel_lines = Vec::new();
            render_feed_item_lines_with_emotes(
                &sticker_item,
                28,
                use_color,
                &sixel_renderer,
                &mut sixel_lines,
            );
            assert_eq!(
                sixel_lines.len(),
                2,
                "sticker-only item (use_color={use_color}) must render body line: {sixel_lines:?}"
            );
            assert!(sixel_lines[1].contains("\x1b[s\x1b[8m😀\x1b[28m\x1b[u\x1bP0;1;0q"));
            for line in &sixel_lines {
                assert!(display_width_ansi(line) <= 28);
            }
        }

        // 2. Text 降级模式：非内联换行后第 2 行必须渲染 [表情] 降级文本
        let mut text_lines = Vec::new();
        render_feed_item_lines_with_emotes(&sticker_item, 28, true, &text_renderer, &mut text_lines);
        assert_eq!(text_lines.len(), 2, "text fallback must render [表情] body line: {text_lines:?}");
        assert!(text_lines[1].contains("[表情]"));
        for line in &text_lines {
            assert!(display_width_ansi(line) <= 28);
        }

        // 3. Plain / disabled 模式：无正文可展示，不得输出多余空白缩进行
        let mut plain_lines = Vec::new();
        render_feed_item_lines_with_emotes(
            &sticker_item,
            28,
            false,
            &EmoteRenderer::disabled(),
            &mut plain_lines,
        );
        assert_eq!(plain_lines.len(), 1);

        // 4. 空正文且无贴纸：即便是 Sixel 模式也不得输出多余空白缩进行
        let empty_item = FeedItem {
            id: 11,
            time: "12:00:01".to_string(),
            kind: FeedItemKind::Danmaku {
                uid: 1001,
                uname: "非常非常长的前缀观众昵称".to_string(),
                text: String::new(),
                medal: Some(("粉丝牌名称".to_string(), 25)),
                guard_level: 3,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
        };
        let mut empty_lines = Vec::new();
        render_feed_item_lines_with_emotes(&empty_item, 28, false, &sixel_renderer, &mut empty_lines);
        assert_eq!(empty_lines.len(), 1);
    }

    #[test]
    fn ws_self_echo_dedup_backfills_room_emotes_and_sticker_and_upgrades_render() {
        use crate::ui::emote::encode::tests::make_test_png;
        use crate::ui::emote::{CellPixelSize, EmoteProtocol, EmoteStore};

        let dir = tempfile::tempdir().unwrap();
        let room_emote_url = "https://example.com/room_custom.png";
        let sticker_url = "https://example.com/self_sticker.png";
        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::Sixel,
            CellPixelSize {
                cell_w: 10,
                cell_h: 20,
            },
            false,
        ));
        store.seed_raw_png(room_emote_url, &make_test_png(32, 32));
        store.seed_raw_png(sticker_url, &make_test_png(48, 48));
        let renderer = EmoteRenderer::with_store(Arc::clone(&store));

        let mut feed: VecDeque<FeedItem> = VecDeque::new();
        let mut next_feed_id = 1u64;
        let mut unread = 0usize;
        // 历史中已有他人同文案（id=1）和自己更早的一条未带图历史弹幕（id=2），均不得被后续绑定 ID 的回填误改
        let other_id = push_feed(
            &mut feed,
            &mut next_feed_id,
            "12:00:00".to_string(),
            FeedItemKind::Danmaku {
                uid: 2002,
                uname: "其他观众".to_string(),
                text: "打call[房间专属]".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: false,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        let old_self_id = push_feed(
            &mut feed,
            &mut next_feed_id,
            "11:50:00".to_string(),
            FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".to_string(),
                text: "打call[房间专属]".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        assert_eq!((other_id, old_self_id), (1, 2));

        // 模拟本地连发两条相同弹幕，HTTP SendDone 先行回显（此时 emotes 为空）并精确绑定 local_feed_id
        let mut tracker = SelfEchoTracker::default();
        let t0 = Instant::now();
        tracker.on_send_start(1, "打call[房间专属]".to_string(), t0);
        tracker.on_send_start(2, "打call[房间专属]".to_string(), t0);
        assert!(tracker.on_http_done(1, t0));
        let first_echo_id = push_feed(
            &mut feed,
            &mut next_feed_id,
            "12:00:01".to_string(),
            FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".to_string(),
                text: "打call[房间专属]".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        tracker.bind_local_feed_id(1, first_echo_id);

        assert!(tracker.on_http_done(2, t0));
        let second_echo_id = push_feed(
            &mut feed,
            &mut next_feed_id,
            "12:00:02".to_string(),
            FeedItemKind::Danmaku {
                uid: 999,
                uname: "我".to_string(),
                text: "打call[房间专属]".to_string(),
                medal: None,
                guard_level: 0,
                is_admin: false,
                is_self: true,
                color_rgb: 0xFFFFFF,
                dmid: None,
                reply_mid: None,
                reply_uname: None,
                mentions_self: false,
                emotes: HashMap::new(),
                sticker_url: None,
            },
            false,
            &mut unread,
        );
        tracker.bind_local_feed_id(2, second_echo_id);

        let ws_emotes = HashMap::from([("[房间专属]".to_string(), room_emote_url.to_string())]);
        let mut queued_batches: Vec<Vec<String>> = Vec::new();

        // 第 1 条 WS is_self 广播被去重：按 FIFO 精确回填第 1 条本地回显（first_echo_id=3）并触发预取
        let skipped_1 = try_dedup_ws_self_danmaku(
            &mut tracker,
            &mut feed,
            "打call[房间专属]",
            &ws_emotes,
            Some(sticker_url),
            t0,
            |txt, em, su| {
                let (urls, _) = renderer.inspect_uncached_for_tui(txt, em, su);
                queued_batches.push(urls);
            },
        );
        assert!(skipped_1);
        assert_eq!(queued_batches.len(), 1);
        assert!(queued_batches[0].contains(&room_emote_url.to_string()));
        assert!(queued_batches[0].contains(&sticker_url.to_string()));

        // 第 2 条 WS is_self 广播被去重：按 FIFO 精确回填第 2 条本地回显（second_echo_id=4）
        let skipped_2 = try_dedup_ws_self_danmaku(
            &mut tracker,
            &mut feed,
            "打call[房间专属]",
            &ws_emotes,
            None,
            t0,
            |txt, em, su| {
                let (urls, _) = renderer.inspect_uncached_for_tui(txt, em, su);
                queued_batches.push(urls);
            },
        );
        assert!(skipped_2);
        assert_eq!(queued_batches.len(), 2);

        // 若绑定的 local_feed_id 已被队列淘汰，绝不能误改历史上同文案的旧 is_self 条目（old_self_id=2）
        assert!(!backfill_self_echo_emotes(
            &mut feed,
            Some(9999),
            "打call[房间专属]",
            &ws_emotes,
            Some(sticker_url),
        ));

        // 他人消息（id=1）和更早的历史自己消息（id=2）保持原状
        for idx in [0usize, 1usize] {
            match &feed[idx].kind {
                FeedItemKind::Danmaku { emotes, sticker_url: su, .. } => {
                    assert!(emotes.is_empty(), "feed[{idx}] must remain untouched");
                    assert!(su.is_none(), "feed[{idx}] sticker must remain untouched");
                }
                _ => panic!("expected Danmaku"),
            }
        }
        // 第 1 条发送（feed[2], id=3）拿到第 1 条 WS 的 emotes + sticker_url（严格 FIFO）
        match &feed[2].kind {
            FeedItemKind::Danmaku { emotes, sticker_url: su, .. } => {
                assert_eq!(emotes.get("[房间专属]").map(String::as_str), Some(room_emote_url));
                assert_eq!(su.as_deref(), Some(sticker_url));
            }
            _ => panic!("expected Danmaku"),
        }
        // 第 2 条发送（feed[3], id=4）拿到第 2 条 WS 的 emotes（sticker_url 为 None）
        match &feed[3].kind {
            FeedItemKind::Danmaku { emotes, sticker_url: su, .. } => {
                assert_eq!(emotes.get("[房间专属]").map(String::as_str), Some(room_emote_url));
                assert!(su.is_none());
            }
            _ => panic!("expected Danmaku"),
        }

        // 后台预取完成后，原本空 emotes 的第 2 条本地回显（feed[3]）应成功升级渲染为 Sixel 内联图形
        assert!(store.prefetch_urls([room_emote_url]));
        let mut rendered = Vec::new();
        render_feed_item_lines_with_emotes(&feed[3], 80, false, &renderer, &mut rendered);
        assert_eq!(rendered.len(), 1);
        assert!(
            rendered[0].contains("\x1b[s\x1b[8m😀\x1b[28m\x1b[u\x1bP0;1;0q"),
            "backfilled room emote should upgrade to inline graphic: {:?}",
            rendered[0]
        );
    }
}
