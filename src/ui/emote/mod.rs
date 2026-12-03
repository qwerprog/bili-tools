pub mod cache;
pub mod encode;
pub mod layout;

#[allow(unused_imports)]
pub use cache::{EmoteStore, normalize_emote_url, url_sha256_hex};
#[allow(unused_imports)]
pub use encode::{
    CellPixelSize, KITTY_DELETE_ALL, SIXEL_LINE_RESERVE, SYNC_OUTPUT_BEGIN, SYNC_OUTPUT_END,
};
#[allow(unused_imports)]
pub use layout::{
    GRAPHIC_EMOTE_DISPLAY_WIDTH, RawToken, RenderedLine, ResolvedSegment, parse_emote_tokens,
    render_segments_line, segments_display_width, truncate_resolved_segments,
    wrap_resolved_segments,
};

use clap::ValueEnum;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::sync::Arc;

/// CLI 开关 `--emote=auto|sixel|kitty|iterm|text|off`
#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmoteMode {
    /// 自动探测终端图形协议（不支持或 SSH 时降级为 ANSI 高亮文本）
    #[default]
    Auto,
    /// 强制使用 Sixel 协议（需配合 TTY 输出）
    Sixel,
    /// 强制使用 Kitty Graphics 协议（需配合 TTY 输出）
    Kitty,
    /// 强制使用 iTerm2 OSC 1337 协议（需配合 TTY 输出）
    Iterm,
    /// 强制降级为 ANSI 高亮 `[表情]` 文本（不拉取图片）
    Text,
    /// 完全关闭表情解析与渲染，始终输出原始纯文本
    Off,
}

impl EmoteMode {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Sixel => 1,
            Self::Kitty => 2,
            Self::Iterm => 3,
            Self::Text => 4,
            Self::Off => 5,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Sixel,
            2 => Self::Kitty,
            3 => Self::Iterm,
            4 => Self::Text,
            5 => Self::Off,
            _ => Self::Auto,
        }
    }
}

/// 运行期最终生效的表情渲染协议
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmoteProtocol {
    Sixel,
    Kitty,
    ITerm2,
    /// ANSI 高亮 `[doge]` 文本（无图形转义序列）
    Text,
    /// 原始纯文本（`--json` / 非 TTY 管道 / `--emote=off` / `--no-color` / `-q`）
    Plain,
}

impl EmoteProtocol {
    pub fn is_graphical(self) -> bool {
        matches!(self, Self::Sixel | Self::Kitty | Self::ITerm2)
    }
}

/// 终端能力探测所需的环境变量快照（纯数据结构，便于确定性单测）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalEnv {
    pub term: String,
    pub term_program: String,
    pub lc_terminal: String,
    pub kitty_window_id: bool,
    pub ghostty_resources_dir: bool,
    pub wezterm: bool,
    pub iterm_session_id: bool,
    pub konsole_version: Option<u32>,
    pub is_ssh: bool,
    pub is_multiplexer: bool,
    pub no_color_env: bool,
}

impl TerminalEnv {
    pub fn from_env() -> Self {
        let non_empty = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let term = std::env::var("TERM").unwrap_or_default();
        let term_lower = term.to_ascii_lowercase();
        let konsole_version = std::env::var("KONSOLE_VERSION")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let is_multiplexer = non_empty("TMUX")
            || non_empty("STY")
            || term_lower.starts_with("screen")
            || term_lower.starts_with("tmux");

        Self {
            term,
            term_program: std::env::var("TERM_PROGRAM").unwrap_or_default(),
            lc_terminal: std::env::var("LC_TERMINAL").unwrap_or_default(),
            kitty_window_id: non_empty("KITTY_WINDOW_ID"),
            ghostty_resources_dir: non_empty("GHOSTTY_RESOURCES_DIR"),
            wezterm: non_empty("WEZTERM_EXECUTABLE") || non_empty("WEZTERM_PANE"),
            iterm_session_id: non_empty("ITERM_SESSION_ID"),
            konsole_version,
            is_ssh: non_empty("SSH_CONNECTION") || non_empty("SSH_TTY") || non_empty("SSH_CLIENT"),
            is_multiplexer,
            no_color_env: non_empty("NO_COLOR"),
        }
    }
}

/// 根据终端环境变量自动探测最合适的内联图形协议（SSH / 复用器 / 未知终端安全降级为 `Text`）
pub fn detect_protocol_from_env(env: &TerminalEnv) -> EmoteProtocol {
    if env.is_ssh || env.is_multiplexer {
        return EmoteProtocol::Text;
    }

    let term = env.term.trim().to_ascii_lowercase();
    let prog = env.term_program.trim().to_ascii_lowercase();
    let lc = env.lc_terminal.trim().to_ascii_lowercase();

    if term == "dumb" {
        return EmoteProtocol::Plain;
    }

    // 1. Kitty Graphics Protocol (kitty / ghostty / wezterm)
    if env.kitty_window_id
        || env.ghostty_resources_dir
        || env.wezterm
        || term.contains("kitty")
        || term.contains("ghostty")
        || matches!(prog.as_str(), "kitty" | "ghostty" | "wezterm")
    {
        return EmoteProtocol::Kitty;
    }

    // 2. iTerm2 OSC 1337
    if env.iterm_session_id
        || matches!(prog.as_str(), "iterm.app" | "iterm2")
        || lc == "iterm2"
    {
        return EmoteProtocol::ITerm2;
    }

    // 3. Sixel (foot 及其他明确支持 Sixel 的终端)
    if term.starts_with("foot")
        || term.starts_with("mlterm")
        || term.starts_with("yaft")
        || term.starts_with("contour")
        || term.starts_with("xterm-sixel")
        || term.starts_with("vt340")
        || matches!(
            prog.as_str(),
            "foot" | "contour" | "mintty" | "blackbox" | "rio" | "bobcat"
        )
        || env.konsole_version.is_some_and(|v| v >= 220400)
    {
        return EmoteProtocol::Sixel;
    }

    EmoteProtocol::Text
}

/// 解析最终生效协议，严格执行结构化输出与非 TTY 管道隔离策略：
/// - 只要 `--json`、`--quiet`、`--emote=off` 或 `stdout` 非 TTY，一律返回 `Plain`，绝不输出任何图形或 ANSI 转义
pub fn resolve_effective_protocol(
    mode: EmoteMode,
    is_json: bool,
    is_quiet: bool,
    is_no_color: bool,
    stdout_is_tty: bool,
    env: &TerminalEnv,
) -> EmoteProtocol {
    if is_json || !stdout_is_tty || is_quiet || mode == EmoteMode::Off {
        return EmoteProtocol::Plain;
    }

    let color_disabled =
        is_no_color || env.no_color_env || env.term.trim().eq_ignore_ascii_case("dumb");

    match mode {
        EmoteMode::Off => EmoteProtocol::Plain,
        EmoteMode::Text => {
            if color_disabled {
                EmoteProtocol::Plain
            } else {
                EmoteProtocol::Text
            }
        }
        EmoteMode::Sixel => EmoteProtocol::Sixel,
        EmoteMode::Kitty => EmoteProtocol::Kitty,
        EmoteMode::Iterm => EmoteProtocol::ITerm2,
        EmoteMode::Auto => {
            if color_disabled {
                EmoteProtocol::Plain
            } else {
                detect_protocol_from_env(env)
            }
        }
    }
}

/// 终端内联 B 站表情统一渲染器（线程安全、支持同步并发预取与 TUI 后台异步预取）
#[derive(Clone)]
pub struct EmoteRenderer {
    store: Arc<EmoteStore>,
}

impl EmoteRenderer {
    /// 根据当前 CLI 全局标志、终端 TTY 状态、`TIOCGWINSZ` 与用户缓存目录构建渲染器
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
        if protocol == EmoteProtocol::Plain {
            return Self::disabled();
        }
        let cell = if protocol == EmoteProtocol::Sixel {
            CellPixelSize::detect()
        } else {
            CellPixelSize::default()
        };
        let cache_dir = crate::utils::paths::emote_cache_dir().ok();
        Self {
            store: Arc::new(EmoteStore::new(cache_dir, protocol, cell, true)),
        }
    }

    /// 零开销禁用实例（始终原样输出纯文本，不碰磁盘与网络）
    pub fn disabled() -> Self {
        Self {
            store: Arc::new(EmoteStore::new(
                None,
                EmoteProtocol::Plain,
                CellPixelSize::default(),
                false,
            )),
        }
    }

    pub fn with_store(store: Arc<EmoteStore>) -> Self {
        Self { store }
    }

    pub fn store_handle(&self) -> Arc<EmoteStore> {
        Arc::clone(&self.store)
    }

    pub fn protocol(&self) -> EmoteProtocol {
        self.store.protocol()
    }

    pub fn is_active(&self) -> bool {
        self.protocol() != EmoteProtocol::Plain
    }

    pub fn is_graphical(&self) -> bool {
        self.protocol().is_graphical()
    }

    pub fn is_kitty(&self) -> bool {
        self.protocol() == EmoteProtocol::Kitty
    }

    pub fn is_sixel(&self) -> bool {
        self.protocol() == EmoteProtocol::Sixel
    }

    /// 扫描整页所有 `(文本, API 表情映射, 可选大图贴纸 URL)`，按需加载免登录小黄脸索引并并发预取全部未命中缓存的图片 URL
    pub fn prefetch_page<'a, I>(&self, items: I)
    where
        I: IntoIterator<Item = (&'a str, &'a HashMap<String, String>, Option<&'a str>)>,
    {
        if !self.is_active() {
            return;
        }

        let mut urls: Vec<String> = Vec::new();
        let mut fallback_candidates: Vec<String> = Vec::new();

        for (text, api_emotes, sticker_url) in items {
            if let Some(su) = sticker_url.and_then(normalize_emote_url) {
                urls.push(su);
            }
            for tok in parse_emote_tokens(text) {
                if let RawToken::Bracket(name) = tok {
                    if let Some(raw_url) = api_emotes.get(name) {
                        if let Some(u) = normalize_emote_url(raw_url) {
                            urls.push(u);
                        }
                    } else {
                        fallback_candidates.push(name.to_string());
                    }
                }
            }
        }

        // 仅当存在未被 API `content.emote`/`emots` 覆盖的 `[...]` 候选时，才按需拉取/读取免登录小黄脸索引
        if !fallback_candidates.is_empty() {
            for name in &fallback_candidates {
                if let Some(url) = self.store.lookup_fallback_url(name, true) {
                    urls.push(url);
                }
            }
        }

        if self.is_graphical() && !urls.is_empty() {
            self.store.prefetch_urls(urls.iter().map(String::as_str));
        }
    }

    /// 供 TUI 非阻塞路径调用：仅做纯内存/词法扫描，返回尚未进入内存缓存的 URL 列表与是否需要后台加载小黄脸索引
    pub fn inspect_uncached_for_tui(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        sticker_url: Option<&str>,
    ) -> (Vec<String>, Vec<String>) {
        if !self.is_active() {
            return (Vec::new(), Vec::new());
        }
        let mut uncached_urls = Vec::new();
        let mut unresolved_tokens = Vec::new();

        if let Some(su) = sticker_url.and_then(normalize_emote_url)
            && self.is_graphical()
            && self.store.get_cached_sequence(&su).is_none()
            && !self.store.is_known_in_memory(&su)
        {
            uncached_urls.push(su);
        }

        for tok in parse_emote_tokens(text) {
            if let RawToken::Bracket(name) = tok {
                if let Some(raw_url) = api_emotes.get(name) {
                    if let Some(u) = normalize_emote_url(raw_url)
                        && self.is_graphical()
                        && self.store.get_cached_sequence(&u).is_none()
                        && !self.store.is_known_in_memory(&u)
                    {
                        uncached_urls.push(u);
                    }
                } else if let Some(u) = self.store.lookup_fallback_url(name, false) {
                    if self.is_graphical()
                        && self.store.get_cached_sequence(&u).is_none()
                        && !self.store.is_known_in_memory(&u)
                    {
                        uncached_urls.push(u);
                    }
                } else {
                    unresolved_tokens.push(name.to_string());
                }
            }
        }

        (uncached_urls, unresolved_tokens)
    }

    /// 将单段文本解析为带精确列宽与图形序列的逻辑片段列表
    pub fn resolve_segments(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        allow_fallback_fetch: bool,
    ) -> Vec<ResolvedSegment> {
        if !self.is_active() || text.is_empty() {
            return vec![ResolvedSegment::Text(text.to_string())];
        }

        let mut out: Vec<ResolvedSegment> = Vec::new();
        let graphical = self.is_graphical();
        let is_sixel = self.is_sixel();

        for tok in parse_emote_tokens(text) {
            match tok {
                RawToken::Text(s) => push_resolved_text(&mut out, s),
                RawToken::Bracket(name) => {
                    if let Some(raw_url) = api_emotes.get(name) {
                        if graphical
                            && let Some(seq) = self.store.get_cached_sequence(raw_url)
                        {
                            out.push(ResolvedSegment::Graphic { seq, is_sixel });
                        } else {
                            // 已知表情但处于 Text 模式、URL 为空/无效、或图片下载/解码失败 -> 优雅降级
                            out.push(ResolvedSegment::FallbackEmote(name.to_string()));
                        }
                    } else if let Some(fb_url) =
                        self.store.lookup_fallback_url(name, allow_fallback_fetch)
                    {
                        if graphical
                            && let Some(seq) = self.store.get_cached_sequence(&fb_url)
                        {
                            out.push(ResolvedSegment::Graphic { seq, is_sixel });
                        } else {
                            out.push(ResolvedSegment::FallbackEmote(name.to_string()));
                        }
                    } else {
                        // 非表情普通方括号文本（如 arr[0]、[TODO]、[UP]），原样保留为普通文本
                        push_resolved_text(&mut out, name);
                    }
                }
            }
        }

        if out.is_empty() {
            out.push(ResolvedSegment::Text(String::new()));
        }
        out
    }

    /// 解析直播弹幕文本（同时支持行内 `[doge]` 与直播间大图表情贴纸 `sticker_url`）
    pub fn resolve_live_danmaku_segments(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        sticker_url: Option<&str>,
        allow_fallback_fetch: bool,
    ) -> Vec<ResolvedSegment> {
        if !self.is_active() {
            return vec![ResolvedSegment::Text(text.to_string())];
        }
        if let Some(su) = sticker_url
            && !su.trim().is_empty()
        {
            if self.is_graphical()
                && let Some(seq) = self.store.get_cached_sequence(su)
            {
                return vec![ResolvedSegment::Graphic {
                    seq,
                    is_sixel: self.is_sixel(),
                }];
            }
            let label = if text.starts_with('[') && text.ends_with(']') {
                text.to_string()
            } else {
                format!("[{text}]")
            };
            return vec![ResolvedSegment::FallbackEmote(label)];
        }
        self.resolve_segments(text, api_emotes, allow_fallback_fetch)
    }

    /// 自动换行并渲染单段文本（按图形表情宽度 `2` 精确计算折行边界）
    pub fn wrap_and_render<F>(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        max_width: usize,
        use_color: bool,
        paint_sixel_bg: bool,
        mut style_text: F,
    ) -> Vec<RenderedLine>
    where
        F: FnMut(&str) -> String,
    {
        let resolved = self.resolve_segments(text, api_emotes, false);
        let wrapped = wrap_resolved_segments(&resolved, max_width);
        wrapped
            .iter()
            .map(|line| render_segments_line(line, use_color, paint_sixel_bg, &mut style_text))
            .collect()
    }

    /// 截断到目标列宽并渲染为单行（适用于表格单元格，确保图形表情不溢出列宽且不截断转义码）
    pub fn truncate_and_render<F>(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        max_width: usize,
        use_color: bool,
        style_text: F,
    ) -> RenderedLine
    where
        F: FnMut(&str) -> String,
    {
        let resolved = self.resolve_segments(text, api_emotes, false);
        let truncated = truncate_resolved_segments(&resolved, max_width);
        render_segments_line(&truncated, use_color, false, style_text)
    }

    /// 不换行不截断，直接内联渲染单行（适用于流式弹幕输出）
    pub fn render_inline_line<F>(
        &self,
        text: &str,
        api_emotes: &HashMap<String, String>,
        sticker_url: Option<&str>,
        use_color: bool,
        style_text: F,
    ) -> RenderedLine
    where
        F: FnMut(&str) -> String,
    {
        let resolved = self.resolve_live_danmaku_segments(text, api_emotes, sticker_url, false);
        render_segments_line(&resolved, use_color, false, style_text)
    }
}

fn push_resolved_text(out: &mut Vec<ResolvedSegment>, slice: &str) {
    if slice.is_empty() {
        return;
    }
    if let Some(ResolvedSegment::Text(existing)) = out.last_mut() {
        existing.push_str(slice);
    } else {
        out.push(ResolvedSegment::Text(slice.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::emote::encode::tests::make_test_png;

    #[test]
    fn strict_isolation_for_json_non_tty_quiet_no_color_and_off() {
        let kitty_env = TerminalEnv {
            term: "xterm-kitty".to_string(),
            kitty_window_id: true,
            ..Default::default()
        };

        // --json 即使显式传 --emote=sixel/kitty/iterm/text 也绝不输出任何图形或 ANSI 序列
        for mode in [
            EmoteMode::Auto,
            EmoteMode::Sixel,
            EmoteMode::Kitty,
            EmoteMode::Iterm,
            EmoteMode::Text,
            EmoteMode::Off,
        ] {
            assert_eq!(
                resolve_effective_protocol(mode, true, false, false, true, &kitty_env),
                EmoteProtocol::Plain,
                "json mode must force Plain for {mode:?}"
            );
            // 非 TTY（管道/重定向）同理必须输出纯文本
            assert_eq!(
                resolve_effective_protocol(mode, false, false, false, false, &kitty_env),
                EmoteProtocol::Plain,
                "non-tty stdout must force Plain for {mode:?}"
            );
            // --quiet 同理
            assert_eq!(
                resolve_effective_protocol(mode, false, true, false, true, &kitty_env),
                EmoteProtocol::Plain,
                "quiet mode must force Plain for {mode:?}"
            );
        }

        // --emote=off 在 TTY 下也必须完全禁用
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Off, false, false, false, true, &kitty_env),
            EmoteProtocol::Plain
        );
        // --no-color 在 auto 与 text 下不得输出 ANSI
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, true, true, &kitty_env),
            EmoteProtocol::Plain
        );
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Text, false, false, true, true, &kitty_env),
            EmoteProtocol::Plain
        );
    }

    #[test]
    fn auto_detects_foot_kitty_ghostty_wezterm_iterm_and_degrades_ssh_tmux() {
        let foot = TerminalEnv {
            term: "foot-extra".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &foot),
            EmoteProtocol::Sixel
        );

        for env in [
            TerminalEnv {
                term: "xterm-kitty".to_string(),
                ..Default::default()
            },
            TerminalEnv {
                ghostty_resources_dir: true,
                term: "xterm-256color".to_string(),
                ..Default::default()
            },
            TerminalEnv {
                term_program: "WezTerm".to_string(),
                term: "xterm-256color".to_string(),
                ..Default::default()
            },
        ] {
            assert_eq!(
                resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &env),
                EmoteProtocol::Kitty
            );
        }

        let iterm = TerminalEnv {
            term_program: "iTerm.app".to_string(),
            term: "xterm-256color".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &iterm),
            EmoteProtocol::ITerm2
        );

        // SSH / tmux / 未知终端优雅降级为 ANSI 高亮文本
        let ssh_foot = TerminalEnv {
            term: "foot".to_string(),
            is_ssh: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &ssh_foot),
            EmoteProtocol::Text
        );

        let tmux_kitty = TerminalEnv {
            term: "tmux-256color".to_string(),
            kitty_window_id: true,
            is_multiplexer: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &tmux_kitty),
            EmoteProtocol::Text
        );

        let generic = TerminalEnv {
            term: "xterm-256color".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Auto, false, false, false, true, &generic),
            EmoteProtocol::Text
        );

        // 显式指定协议时在 TTY 下允许覆盖 auto 探测
        assert_eq!(
            resolve_effective_protocol(EmoteMode::Sixel, false, false, false, true, &ssh_foot),
            EmoteProtocol::Sixel
        );
    }

    #[test]
    fn missing_url_and_unknown_brackets_degrade_gracefully_with_accurate_widths() {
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
        store.seed_raw_png(doge_url, &make_test_png(32, 32));
        store.seed_fallback_index(HashMap::from([(
            "[笑哭]".to_string(),
            "https://example.com/missing_404.png".to_string(),
        )]));

        let renderer = EmoteRenderer::with_store(store);
        let api_map = HashMap::from([
            ("[doge]".to_string(), doge_url.to_string()),
            ("[空地址]".to_string(), String::new()),
        ]);

        // 1. 命中的 [doge] 渲染为 2 列宽 Sixel 图形；
        // 2. API 中 URL 为空的 [空地址] 降级为高亮文本（宽 8）；
        // 3. 兜底索引中图片未缓存/下载失败的 [笑哭] 降级为高亮文本（宽 6）；
        // 4. 非表情普通代码 arr[0] 保持原样普通文本（宽 6）。
        let segs = renderer.resolve_segments("A[doge][空地址][笑哭]arr[0]", &api_map, false);
        assert_eq!(segs.len(), 5);
        assert_eq!(segs[0], ResolvedSegment::Text("A".to_string()));
        assert!(matches!(segs[1], ResolvedSegment::Graphic { is_sixel: true, .. }));
        assert_eq!(segs[2], ResolvedSegment::FallbackEmote("[空地址]".to_string()));
        assert_eq!(segs[3], ResolvedSegment::FallbackEmote("[笑哭]".to_string()));
        assert_eq!(segs[4], ResolvedSegment::Text("arr[0]".to_string()));

        // 总宽度 = 1 ("A") + 2 ([doge]图形) + 8 ("[空地址]") + 6 ("[笑哭]") + 6 ("arr[0]") = 23
        assert_eq!(segments_display_width(&segs), 23);

        let rendered = render_segments_line(&segs, true, false, |s| s.to_string());
        assert_eq!(rendered.visual_width, 23);
        assert!(rendered.has_sixel);
        // 缺失 URL 的表情包含原文字且被 ANSI 高亮，不含多余破损 Sixel
        assert!(rendered.text.contains("[空地址]"));
        assert!(rendered.text.contains("[笑哭]"));
        assert!(rendered.text.contains("arr[0]"));
        assert_eq!(rendered.text.matches("\x1bP0;1;0q").count(), 1);
    }

    #[test]
    fn disabled_plain_renderer_never_emits_escape_codes() {
        let renderer = EmoteRenderer::disabled();
        let api_map = HashMap::from([("[doge]".to_string(), "https://example.com/doge.png".to_string())]);
        let lines = renderer.wrap_and_render("你好[doge][笑哭]", &api_map, 40, true, false, |s| {
            s.to_string()
        });
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "你好[doge][笑哭]");
        assert!(!lines[0].text.contains('\x1b'));
        assert!(!lines[0].has_sixel);
        assert_eq!(lines[0].visual_width, crate::utils::string::display_width("你好[doge][笑哭]"));
    }

    #[test]
    fn live_sticker_renders_inline_graphic_or_bracketed_fallback_and_keeps_plain_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(EmoteStore::new(
            Some(dir.path().to_path_buf()),
            EmoteProtocol::ITerm2,
            CellPixelSize::default(),
            false,
        ));
        let url = "https://example.com/live_zan.png";
        store.seed_raw_png(url, &make_test_png(40, 40));

        let renderer = EmoteRenderer::with_store(store);
        let empty = HashMap::new();
        let line = renderer.render_inline_line("赞", &empty, Some(url), true, |s| s.to_string());
        assert_eq!(line.visual_width, 2);
        assert!(line.text.starts_with("\x1b]1337;File=inline=1;width=2;height=1:"));

        // 缺失图片时降级为 [赞]
        let fb = renderer.render_inline_line(
            "赞",
            &empty,
            Some("https://example.com/missing.png"),
            false,
            |s| s.to_string(),
        );
        assert_eq!(fb.text, "[赞]");
        assert_eq!(fb.visual_width, 4);

        // Plain 模式下原样保留 "赞"
        let plain = EmoteRenderer::disabled().render_inline_line(
            "赞",
            &empty,
            Some(url),
            false,
            |s| s.to_string(),
        );
        assert_eq!(plain.text, "赞");
        assert!(!plain.text.contains('\x1b'));
    }
}
