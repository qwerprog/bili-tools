use crate::ui::emote::{
    EmoteRenderer, SIXEL_LINE_RESERVE, render_segments_line, sanitize_single_line_text,
    segments_display_width, truncate_resolved_segments, wrap_resolved_segments,
};
use crate::ui::theme::{
    BILI_CYAN, BILI_PINK, color_enabled, muted, paint, paint_bold, terminal_width,
};
use crate::utils::string::{display_width, truncate_to_width};
use crossterm::style::Color;
use std::collections::HashMap;
use unicode_width::UnicodeWidthChar;

/// 按终端显示列宽对长文本自动换行（保留原有换行并确保每行不超过 max_width）
pub fn wrap_to_width(s: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(2);
    let mut lines = Vec::new();
    for raw_line in s.split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut w = 0usize;
        for ch in raw_line.chars() {
            if ch == '\r' {
                continue;
            }
            let ch = if ch == '\t' { ' ' } else { ch };
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > max_width && !current.is_empty() {
                lines.push(current);
                current = String::new();
                w = 0;
            }
            current.push(ch);
            w += cw;
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// 计算水平滚动输入窗口可见文本与光标列偏移（保证多字节中文下光标始终可见）
pub fn slice_input_window(chars: &[char], cursor_idx: usize, max_cols: usize) -> (String, usize) {
    if chars.is_empty() {
        return (String::new(), 0);
    }
    let cursor_idx = cursor_idx.min(chars.len());
    let mut start = 0usize;

    // 保证 start..cursor_idx 的显示列宽不超过 max_cols
    loop {
        let w: usize = chars[start..cursor_idx]
            .iter()
            .map(|c| UnicodeWidthChar::width(*c).unwrap_or(0))
            .sum();
        if w <= max_cols.saturating_sub(2) || start >= cursor_idx {
            break;
        }
        start += 1;
    }

    let mut out = String::new();
    let mut used = 0usize;
    let mut cursor_col = 0usize;
    for (i, &ch) in chars[start..].iter().enumerate() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > max_cols {
            break;
        }
        if start + i == cursor_idx {
            cursor_col = used;
        }
        out.push(ch);
        used += cw;
    }
    if cursor_idx >= start + out.chars().count() {
        cursor_col = used;
    }
    (out, cursor_col)
}

fn skip_st_terminated(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_osc_terminated(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == 0x07 {
            return i + 1;
        }
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_kitty_display_cols(apc_body: &str) -> usize {
    let Some(rest) = apc_body.strip_prefix('G') else {
        return 0;
    };
    let header = rest.split(';').next().unwrap_or("");
    let mut is_transmit = false;
    let mut no_cursor_move = false;
    let mut cols: Option<usize> = None;
    for part in header.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            match k {
                "a" if v == "T" || v == "p" => is_transmit = true,
                "C" if v == "1" => no_cursor_move = true,
                "c" => cols = v.parse::<usize>().ok(),
                _ => {}
            }
        }
    }
    if is_transmit && !no_cursor_move {
        cols.unwrap_or(0)
    } else {
        0
    }
}

fn parse_iterm2_display_cols(osc_body: &str) -> usize {
    let Some(rest) = osc_body.strip_prefix("1337;File=") else {
        return 0;
    };
    let header = rest.split(':').next().unwrap_or("");
    let mut inline = false;
    let mut width: Option<usize> = None;
    for part in header.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            match k {
                "inline" if v == "1" => inline = true,
                "width" => width = v.parse::<usize>().ok(),
                _ => {}
            }
        }
    }
    if inline { width.unwrap_or(0) } else { 0 }
}

/// 识别并消费一个完整的内联 Sixel 图形单元（`\x1b[s ... \x1bP ... \x1b\\ \x1b[u\x1b[<n>C`），
/// 返回 `(结束字节位置, 占据列宽)`
fn match_inline_sixel_unit(s: &str, start: usize) -> Option<(usize, usize)> {
    let rest = s.get(start..)?;
    if !rest.starts_with("\x1b[s") {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = start + 3;
    // 允许可选的前置占位前缀：
    // 1) 隐身 2 列占位字符 `\x1b[8m<ch>\x1b[28m\x1b[u`（支持鼠标划选与选中背景透出）
    // 2) 兼容背景空格占位 `  \x1b[u`
    if let Some(after_conceal) = s.get(i..).and_then(|r| r.strip_prefix("\x1b[8m")) {
        if let Some(end_off) = after_conceal.find("\x1b[28m\x1b[u") {
            i += 4 + end_off + 8;
        }
    } else if s.get(i..).is_some_and(|r| r.starts_with("  \x1b[u")) {
        i += 5;
    }
    if bytes.get(i) != Some(&0x1b) || bytes.get(i + 1) != Some(&b'P') {
        return None;
    }
    i = skip_st_terminated(bytes, i + 2);
    if !s.get(i..)?.starts_with("\x1b[u\x1b[") {
        return None;
    }
    i += 5; // "\x1b[u\x1b["
    let num_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'C') {
        return None;
    }
    let cols = s[num_start..i].parse::<usize>().ok().unwrap_or(1);
    Some((i + 1, cols))
}

fn st_body_end(bytes: &[u8], body_start: usize, seq_end: usize) -> usize {
    if seq_end >= body_start + 2 && bytes[seq_end - 2] == 0x1b && bytes[seq_end - 1] == b'\\' {
        seq_end - 2
    } else {
        seq_end
    }
}

fn kitty_has_more_chunks(apc_body: &str) -> bool {
    let Some(rest) = apc_body.strip_prefix('G') else {
        return false;
    };
    let header = rest.split(';').next().unwrap_or("");
    header.split(',').any(|part| part == "m=1")
}

/// 识别并消费一个完整（可能多分块）的 Kitty Graphics 内联图形单元，返回 `(结束字节位置, 占据列宽)`
fn match_inline_kitty_unit(s: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&0x1b) || bytes.get(start + 1) != Some(&b'_') {
        return None;
    }
    let body_start = start + 2;
    let first_end = skip_st_terminated(bytes, body_start);
    let body_end = st_body_end(bytes, body_start, first_end);
    let first_body = &s[body_start..body_end];
    let cols = parse_kitty_display_cols(first_body);
    let mut end = first_end;
    // 若首块控制头含 `m=1`，连续消费后续分块直至末块（`m=0`）
    if kitty_has_more_chunks(first_body) {
        while end + 2 < bytes.len() && bytes[end] == 0x1b && bytes[end + 1] == b'_' {
            let next_start = end + 2;
            let next_end = skip_st_terminated(bytes, next_start);
            let next_body_end = st_body_end(bytes, next_start, next_end);
            let body = &s[next_start..next_body_end];
            if !body.starts_with('G') {
                break;
            }
            end = next_end;
            if !kitty_has_more_chunks(body) {
                break;
            }
        }
    }
    Some((end, cols))
}

/// 计算含 ANSI CSI / Sixel (DCS) / Kitty (APC) / iTerm2 (OSC 1337) 转义序列文本的可见终端列宽
pub fn display_width_ansi(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut width = 0usize;
    let mut saved_width: Option<usize> = None;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                Some(&b'[') => {
                    let param_start = i + 2;
                    i += 2;
                    let mut final_byte = 0u8;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7E).contains(&b) {
                            final_byte = b;
                            break;
                        }
                    }
                    match final_byte {
                        b's' => saved_width = Some(width),
                        b'u' => {
                            if let Some(sw) = saved_width {
                                width = sw;
                            }
                        }
                        b'C' => {
                            let param = &s[param_start..i.saturating_sub(1)];
                            let n = if param.is_empty() {
                                1
                            } else {
                                param.parse::<usize>().unwrap_or(1)
                            };
                            width += n;
                        }
                        _ => {}
                    }
                    continue;
                }
                Some(&b'P') => {
                    i = skip_st_terminated(bytes, i + 2);
                    continue;
                }
                Some(&b'_') => {
                    let body_start = i + 2;
                    let end = skip_st_terminated(bytes, body_start);
                    let body_end = st_body_end(bytes, body_start, end);
                    width += parse_kitty_display_cols(&s[body_start..body_end]);
                    i = end;
                    continue;
                }
                Some(&b']') => {
                    let body_start = i + 2;
                    let end = skip_osc_terminated(bytes, body_start);
                    let body_end = if end >= body_start + 2
                        && bytes[end - 2] == 0x1b
                        && bytes[end - 1] == b'\\'
                    {
                        end - 2
                    } else if end > body_start && bytes[end - 1] == 0x07 {
                        end - 1
                    } else {
                        end
                    };
                    width += parse_iterm2_display_cols(&s[body_start..body_end]);
                    i = end;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        width += UnicodeWidthChar::width(ch).unwrap_or(0);
        i += ch.len_utf8();
    }

    width
}

/// 按可见终端列宽安全截断含 ANSI / 图形转义序列的字符串，保留转义序列完整并在截断处补全 `…` 与重置序列
pub fn truncate_ansi_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width_ansi(s) <= max_width {
        return s.to_string();
    }

    let target = max_width.saturating_sub(1);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut used = 0usize;
    let mut saw_ansi = false;
    let mut out = String::with_capacity(s.len() + 8);

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            // 1. 原子 Sixel 图形块：放不下时在块前整体截断，绝不拆散保存/恢复光标序列
            if let Some((unit_end, cols)) = match_inline_sixel_unit(s, i) {
                if used + cols > target {
                    break;
                }
                out.push_str(&s[i..unit_end]);
                used += cols;
                i = unit_end;
                continue;
            }
            // 2. 原子 Kitty 图形块（含多分块）
            if let Some((unit_end, cols)) = match_inline_kitty_unit(s, i) {
                if cols > 0 && used + cols > target {
                    break;
                }
                out.push_str(&s[i..unit_end]);
                used += cols;
                i = unit_end;
                continue;
            }
            match bytes.get(i + 1) {
                Some(&b'[') => {
                    saw_ansi = true;
                    let start = i;
                    i += 2;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7E).contains(&b) {
                            break;
                        }
                    }
                    out.push_str(&s[start..i]);
                    continue;
                }
                Some(&b'P') => {
                    let end = skip_st_terminated(bytes, i + 2);
                    out.push_str(&s[i..end]);
                    i = end;
                    continue;
                }
                Some(&b']') => {
                    let body_start = i + 2;
                    let end = skip_osc_terminated(bytes, body_start);
                    let body_end = if end >= body_start + 2
                        && bytes[end - 2] == 0x1b
                        && bytes[end - 1] == b'\\'
                    {
                        end - 2
                    } else if end > body_start && bytes[end - 1] == 0x07 {
                        end - 1
                    } else {
                        end
                    };
                    let cols = parse_iterm2_display_cols(&s[body_start..body_end]);
                    if cols > 0 && used + cols > target {
                        break;
                    }
                    out.push_str(&s[i..end]);
                    used += cols;
                    i = end;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > target {
            break;
        }
        out.push(ch);
        used += cw;
        i += ch.len_utf8();
    }

    out.push('…');
    if saw_ansi {
        out.push_str("\x1b[0m");
    }
    out
}

/// 为整行内容施加全宽背景高亮，同时在内嵌 `\x1b[0m` 重置后自动重新注入背景色，避免局部徽标打断高亮条
pub fn apply_selection_bg(line: &str, cols: usize, bg_sgr: &str) -> String {
    let truncated = truncate_ansi_to_width(line, cols);
    let vis_w = display_width_ansi(&truncated);
    let pad = cols.saturating_sub(vis_w);
    let rebg = truncated.replace("\x1b[0m", &format!("\x1b[0m{bg_sgr}"));
    format!("{bg_sgr}{rebg}{}\x1b[0m", " ".repeat(pad))
}

/// 单元格对齐方式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// 表格单元格（先按纯文本或内联表情宽度计算 CJK 列宽补齐，再施加颜色，彻底避免 ANSI/图形转义序列破坏列对齐）
#[derive(Clone, Debug)]
pub struct Cell {
    pub text: String,
    pub color: Option<Color>,
    pub bold: bool,
    pub emotes: Option<HashMap<String, String>>,
    pub sticker_url: Option<String>,
}

fn style_cell_slice(s: &str, color: Option<Color>, bold: bool, enable_color: bool) -> String {
    if !enable_color || s.is_empty() {
        return s.to_string();
    }
    use crossterm::style::Stylize;
    match (color, bold) {
        (Some(c), true) => s.with(c).bold().to_string(),
        (Some(c), false) => s.with(c).to_string(),
        (None, true) => s.bold().to_string(),
        (None, false) => s.to_string(),
    }
}

impl Cell {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: None,
            bold: false,
            emotes: None,
            sticker_url: None,
        }
    }

    pub fn colored(text: impl Into<String>, color: Color) -> Self {
        Self {
            text: text.into(),
            color: Some(color),
            bold: false,
            emotes: None,
            sticker_url: None,
        }
    }

    pub fn bold_colored(text: impl Into<String>, color: Color) -> Self {
        Self {
            text: text.into(),
            color: Some(color),
            bold: true,
            emotes: None,
            sticker_url: None,
        }
    }

    pub fn muted(text: impl Into<String>) -> Self {
        Self::colored(text, Color::DarkGrey)
    }

    pub fn cyan(text: impl Into<String>) -> Self {
        Self::colored(text, BILI_CYAN)
    }

    pub fn pink(text: impl Into<String>) -> Self {
        Self::colored(text, BILI_PINK)
    }

    /// 为该单元格附加 API 返回的表情 URL 映射（支持内联图形与降级高亮）
    pub fn with_emotes(mut self, emotes: HashMap<String, String>) -> Self {
        if !emotes.is_empty() {
            self.emotes = Some(emotes);
        }
        self
    }

    /// 为该单元格附加直播间大图表情贴纸 URL
    pub fn with_sticker(mut self, sticker_url: Option<String>) -> Self {
        self.sticker_url = sticker_url.filter(|s| !s.trim().is_empty());
        self
    }

    fn render_padded(&self, width: usize, align: Align, enable_color: bool) -> String {
        self.render_padded_with_emotes(width, align, enable_color, None)
            .0
    }

    fn render_padded_with_emotes(
        &self,
        width: usize,
        align: Align,
        enable_color: bool,
        renderer: Option<&EmoteRenderer>,
    ) -> (String, bool) {
        let single_line = sanitize_single_line_text(&self.text);
        if let Some(r) = renderer
            && r.is_active()
            && (self.emotes.is_some()
                || self.sticker_url.is_some()
                || single_line.contains('['))
        {
            let empty_map = HashMap::new();
            let map = self.emotes.as_ref().unwrap_or(&empty_map);
            let resolved = r.resolve_live_danmaku_segments(
                &single_line,
                map,
                self.sticker_url.as_deref(),
                false,
            );
            let truncated = truncate_resolved_segments(&resolved, width);
            let rendered = render_segments_line(&truncated, enable_color, false, |s| {
                style_cell_slice(s, self.color, self.bold, enable_color)
            });
            let pad = width.saturating_sub(rendered.visual_width);
            let formatted = match align {
                Align::Left => format!("{}{}", rendered.text, " ".repeat(pad)),
                Align::Right => format!("{}{}", " ".repeat(pad), rendered.text),
            };
            return (formatted, rendered.has_sixel);
        }

        let truncated = truncate_to_width(&single_line, width);
        let w = display_width(&truncated);
        let pad = width.saturating_sub(w);
        let styled = style_cell_slice(&truncated, self.color, self.bold, enable_color);

        let formatted = match align {
            Align::Left => format!("{styled}{}", " ".repeat(pad)),
            Align::Right => format!("{}{styled}", " ".repeat(pad)),
        };
        (formatted, false)
    }
}

/// 圆角信息卡片组件（用于展示账号详情、直播状态面板、推流信息、视频详情等）
pub struct InfoCard {
    title: String,
    badge: Option<(String, Color)>,
    rows: Vec<(String, Cell)>,
}

impl InfoCard {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            badge: None,
            rows: Vec::new(),
        }
    }

    pub fn with_badge(mut self, text: impl Into<String>, color: Color) -> Self {
        self.badge = Some((text.into(), color));
        self
    }

    pub fn add_row(mut self, key: impl Into<String>, value: Cell) -> Self {
        self.rows.push((key.into(), value));
        self
    }

    pub fn add_plain_row(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.add_row(key, Cell::plain(value))
    }

    #[cfg(test)]
    pub fn render(&self, max_term_width: usize, enable_color: bool) -> String {
        self.render_with_emotes(max_term_width, enable_color, None)
    }

    pub fn render_with_emotes(
        &self,
        max_term_width: usize,
        enable_color: bool,
        renderer: Option<&EmoteRenderer>,
    ) -> String {
        let label_width = self
            .rows
            .iter()
            .map(|(k, _)| display_width(k))
            .max()
            .unwrap_or(6)
            .max(4);

        let empty_map = HashMap::new();
        let max_val_width = self
            .rows
            .iter()
            .map(|(_, v)| {
                if let Some(r) = renderer
                    && r.is_active()
                    && (v.emotes.is_some() || v.sticker_url.is_some() || v.text.contains('['))
                {
                    let map = v.emotes.as_ref().unwrap_or(&empty_map);
                    v.text
                        .split('\n')
                        .map(|line| {
                            let clean = line.trim_end_matches('\r');
                            let resolved = r.resolve_live_danmaku_segments(
                                clean,
                                map,
                                v.sticker_url.as_deref(),
                                false,
                            );
                            segments_display_width(&resolved)
                        })
                        .max()
                        .unwrap_or(0)
                } else {
                    v.text
                        .split('\n')
                        .map(|line| display_width(line.trim_end_matches('\r')))
                        .max()
                        .unwrap_or(0)
                }
            })
            .max()
            .unwrap_or(16);

        let header_plain_width = display_width(&self.title)
            + self
                .badge
                .as_ref()
                .map(|(b, _)| display_width(b) + 3)
                .unwrap_or(0)
            + 4;

        // 内部内容区宽度（不含左右边框 `│ ` 和 ` │`）
        let desired_inner = (label_width + 3 + max_val_width)
            .max(header_plain_width)
            .max(38);
        let cap_inner = max_term_width.saturating_sub(6).max(30);
        let inner_width = desired_inner.min(cap_inner).max(label_width + 3 + 8);
        let val_width = inner_width.saturating_sub(label_width + 3).max(8);

        let border = |s: &str| -> String {
            if enable_color {
                use crossterm::style::Stylize;
                s.dark_grey().to_string()
            } else {
                s.to_string()
            }
        };

        let mut out = Vec::with_capacity(self.rows.len() + 2);

        // 顶部标题边框: ╭─ Title · Badge ──────────╮
        // 若窄终端下标题 + 徽标超出 inner_width + 2，先截断纯文本，确保顶底边框与正文列宽严格一致
        let (title_disp, badge_disp) = if let Some((b_txt, b_col)) = &self.badge {
            let avail = (inner_width + 2).saturating_sub(6); // "─ " + " " + "· " + " "
            let badge_max = (avail / 2).max(avail.saturating_sub(display_width(&self.title)));
            let b_disp = truncate_to_width(b_txt, badge_max);
            let title_max = avail.saturating_sub(display_width(&b_disp));
            let t_disp = truncate_to_width(&self.title, title_max);
            (t_disp, Some((b_disp, *b_col)))
        } else {
            let title_max = (inner_width + 2).saturating_sub(3); // "─ " + " "
            (truncate_to_width(&self.title, title_max), None)
        };

        let mut header_used = 1 + 1 + display_width(&title_disp) + 1; // "─ " + title + " "
        let title_str = if enable_color {
            use crossterm::style::Stylize;
            title_disp.as_str().with(BILI_PINK).bold().to_string()
        } else {
            title_disp
        };

        let badge_segment = if let Some((b_txt, b_col)) = badge_disp {
            header_used += 2 + display_width(&b_txt) + 1; // "· " + badge + " "
            if enable_color {
                use crossterm::style::Stylize;
                format!("{} {} ", "·".dark_grey(), b_txt.as_str().with(b_col).bold())
            } else {
                format!("· {b_txt} ")
            }
        } else {
            String::new()
        };

        let total_top_dashes = (inner_width + 2).saturating_sub(header_used);
        out.push(format!(
            "  {}{}{}{}{}",
            border("╭─ "),
            title_str,
            " ",
            badge_segment,
            border(&format!("{}╮", "─".repeat(total_top_dashes)))
        ));

        for (key, cell) in &self.rows {
            let k_pad = label_width.saturating_sub(display_width(key));
            let key_rendered = if enable_color {
                use crossterm::style::Stylize;
                format!("{}{}", " ".repeat(k_pad), key.as_str().dark_grey())
            } else {
                format!("{}{}", " ".repeat(k_pad), key)
            };
            let blank_key = " ".repeat(label_width);
            let row_used = label_width + 3 + val_width;
            let extra_pad = inner_width.saturating_sub(row_used);

            if let Some(r) = renderer
                && r.is_active()
                && (cell.emotes.is_some()
                    || cell.sticker_url.is_some()
                    || cell.text.contains('['))
            {
                let empty_map = HashMap::new();
                let map = cell.emotes.as_ref().unwrap_or(&empty_map);
                let resolved = r.resolve_live_danmaku_segments(
                    &cell.text,
                    map,
                    cell.sticker_url.as_deref(),
                    false,
                );
                let wrapped = wrap_resolved_segments(&resolved, val_width);
                for (line_idx, segs) in wrapped.iter().enumerate() {
                    let rendered = render_segments_line(segs, enable_color, false, |s| {
                        style_cell_slice(s, cell.color, cell.bold, enable_color)
                    });
                    let val_pad = val_width.saturating_sub(rendered.visual_width);
                    let left_col = if line_idx == 0 {
                        &key_rendered
                    } else {
                        &blank_key
                    };
                    let reserve = if rendered.has_sixel {
                        SIXEL_LINE_RESERVE
                    } else {
                        ""
                    };
                    out.push(format!(
                        "{reserve}  {} {left_col}   {}{}{} {}",
                        border("│"),
                        rendered.text,
                        " ".repeat(val_pad),
                        " ".repeat(extra_pad),
                        border("│")
                    ));
                }
            } else {
                let wrapped = wrap_to_width(&cell.text, val_width);
                for (line_idx, seg) in wrapped.into_iter().enumerate() {
                    let seg_cell = Cell {
                        text: seg,
                        color: cell.color,
                        bold: cell.bold,
                        emotes: None,
                        sticker_url: None,
                    };
                    let val_rendered = seg_cell.render_padded(val_width, Align::Left, enable_color);
                    let left_col = if line_idx == 0 {
                        &key_rendered
                    } else {
                        &blank_key
                    };
                    out.push(format!(
                        "  {} {left_col}   {val_rendered}{} {}",
                        border("│"),
                        " ".repeat(extra_pad),
                        border("│")
                    ));
                }
            }
        }

        out.push(format!(
            "  {}",
            border(&format!("╰{}╯", "─".repeat(inner_width + 2)))
        ));

        out.join("\n")
    }

    pub fn print(&self) {
        self.print_with_emotes(None);
    }

    pub fn print_with_emotes(&self, renderer: Option<&EmoteRenderer>) {
        if crate::cli::output::is_quiet() || crate::cli::output::is_json() {
            return;
        }
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(
            stdout,
            "{}",
            self.render_with_emotes(terminal_width(), color_enabled(), renderer)
        );
    }
}

/// 现代无竖线对齐表格定义列
pub struct Column {
    pub header: &'static str,
    pub width: usize,
    pub align: Align,
}

impl Column {
    pub const fn left(header: &'static str, width: usize) -> Self {
        Self {
            header,
            width,
            align: Align::Left,
        }
    }

    pub const fn right(header: &'static str, width: usize) -> Self {
        Self {
            header,
            width,
            align: Align::Right,
        }
    }
}

/// 打印现代分区标题栏（如：`✦ 搜索视频 · "Rust"`  `共 100 条 · 第 1 页`）
pub fn print_section_header(title: &str, subtitle: Option<&str>) {
    if crate::cli::output::is_quiet() || crate::cli::output::is_json() {
        return;
    }
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let icon = paint_bold("✦", BILI_PINK);
    let title_styled = paint_bold(title, Color::White);
    match subtitle {
        Some(sub) if !sub.is_empty() => {
            let _ = writeln!(
                stdout,
                "  {icon} {title_styled}  {}",
                muted(&format!("({sub})"))
            );
        }
        _ => {
            let _ = writeln!(stdout, "  {icon} {title_styled}");
        }
    }
}

/// 按终端最大列宽自适应压缩表格各列宽度（优先收缩最宽的左对齐文本列，保证不超出窄屏折行）
pub fn compute_responsive_widths(columns: &[Column], max_term_width: usize) -> Vec<usize> {
    let mut widths: Vec<usize> = columns.iter().map(|c| c.width).collect();
    if columns.is_empty() {
        return widths;
    }

    let min_widths: Vec<usize> = columns
        .iter()
        .map(|c| display_width(c.header).max(6).min(c.width))
        .collect();

    let overhead = 2 + columns.len().saturating_sub(1) * 2;
    let target_budget = max_term_width.saturating_sub(overhead);

    while widths.iter().sum::<usize>() > target_budget {
        // 优先压缩可收缩余量最大的列（余量相同时优先压缩左对齐文本列）
        let best_idx = (0..columns.len())
            .filter(|&i| widths[i] > min_widths[i])
            .max_by_key(|&i| {
                let slack = widths[i] - min_widths[i];
                let align_prio = usize::from(columns[i].align == Align::Left);
                (slack, align_prio, widths[i])
            });

        let Some(idx) = best_idx else {
            break;
        };
        widths[idx] -= 1;
    }

    widths
}

/// 渲染并打印对齐数据表格
pub fn print_table(columns: &[Column], rows: &[Vec<Cell>]) {
    print_table_with_emotes(columns, rows, None);
}

/// 渲染并打印支持内联表情的数据表格（Sixel 行自动前置 `\n\x1b[1A`，且图形表情按 2 列精确对齐列宽）
pub fn print_table_with_emotes(
    columns: &[Column],
    rows: &[Vec<Cell>],
    renderer: Option<&EmoteRenderer>,
) {
    if crate::cli::output::is_quiet() || crate::cli::output::is_json() {
        return;
    }
    use std::io::{IsTerminal, Write};
    let enable_color = color_enabled();
    let effective_widths = if std::io::stdout().is_terminal() {
        compute_responsive_widths(columns, terminal_width())
    } else {
        columns.iter().map(|c| c.width).collect()
    };
    let mut stdout = std::io::stdout().lock();

    // 表头
    let header_cells: Vec<String> = columns
        .iter()
        .zip(effective_widths.iter())
        .map(|(col, &w)| {
            Cell::bold_colored(col.header, BILI_PINK).render_padded(w, col.align, enable_color)
        })
        .collect();
    if writeln!(stdout, "  {}", header_cells.join("  ")).is_err() {
        return;
    }

    // 细横线分隔符
    let rule_width: usize =
        effective_widths.iter().sum::<usize>() + columns.len().saturating_sub(1) * 2;
    if writeln!(
        stdout,
        "  {}",
        paint(&"─".repeat(rule_width), Color::DarkGrey)
    )
    .is_err()
    {
        return;
    }

    // 数据行
    for row in rows {
        let mut row_has_sixel = false;
        let rendered_cols: Vec<String> = columns
            .iter()
            .zip(effective_widths.iter())
            .enumerate()
            .map(|(i, (col, &w))| {
                let cell = row.get(i).cloned().unwrap_or_else(|| Cell::plain("-"));
                let (rendered, has_sixel) =
                    cell.render_padded_with_emotes(w, col.align, enable_color, renderer);
                row_has_sixel |= has_sixel;
                rendered
            })
            .collect();
        let reserve = if row_has_sixel { SIXEL_LINE_RESERVE } else { "" };
        if writeln!(stdout, "{reserve}  {}", rendered_cols.join("  ")).is_err() {
            return;
        }
    }
}

/// 渲染现代单行倒计时进度条
pub fn render_countdown_bar(elapsed_secs: u64, total_secs: u64, enable_color: bool) -> String {
    let remaining = total_secs.saturating_sub(elapsed_secs);
    let h = remaining / 3600;
    let m = (remaining % 3600) / 60;
    let s = remaining % 60;

    let ratio = if total_secs == 0 {
        1.0
    } else {
        (elapsed_secs as f64 / total_secs as f64).clamp(0.0, 1.0)
    };
    let bar_width = 18usize;
    let filled = (ratio * bar_width as f64).round() as usize;
    let empty = bar_width.saturating_sub(filled);
    let pct = (ratio * 100.0).round() as u32;

    let filled_bar = "━".repeat(filled);
    let empty_bar = "─".repeat(empty);
    let time_str = format!("{h:02}:{m:02}:{s:02}");

    if enable_color {
        use crossterm::style::Stylize;
        format!(
            "  {} {} {}{} {:>3}%  {} {}  {}",
            "⏳".with(BILI_PINK),
            "定时下播".bold(),
            filled_bar.with(BILI_PINK),
            empty_bar.dark_grey(),
            pct,
            "剩余".dark_grey(),
            time_str.with(BILI_CYAN).bold(),
            "(Ctrl+C 取消)".dark_grey()
        )
    } else {
        format!("  ⏳ 定时下播 [{filled_bar}{empty_bar}] {pct:>3}%  剩余 {time_str}  (Ctrl+C 取消)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_padding_handles_cjk_and_ansi_cleanly() {
        let cell = Cell::colored("已看完", Color::Green);
        // 无颜色模式下精确占 10 列（"已看完" 6 列 + 4 个空格）
        let plain = cell.render_padded(10, Align::Left, false);
        assert_eq!(display_width(&plain), 10);
        assert_eq!(plain, "已看完    ");

        // 启用颜色时末尾依然精确补齐 4 个空格，不被 ANSI 转义码吞掉空格
        let colored = cell.render_padded(10, Align::Left, true);
        assert!(colored.ends_with("    "));
    }

    #[test]
    fn info_card_borders_have_uniform_width() {
        let card = InfoCard::new("账号信息")
            .with_badge("有效", Color::Green)
            .add_plain_row("用户", "测试UP主")
            .add_plain_row("UID", "12345678")
            .add_plain_row("等级", "Lv.6");

        let rendered = card.render(80, false);
        let widths: Vec<usize> = rendered.lines().map(display_width).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "widths={widths:?}\n{rendered}"
        );
    }

    #[test]
    fn info_card_narrow_terminal_maintains_uniform_border_width() {
        let card = InfoCard::new("📅 每日经验与直播签到")
            .with_badge("今日已获 40/65 经验", Color::Red)
            .add_plain_row("每日登录", "✔ 已完成 (+5)");

        let rendered = card.render(36, false);
        let widths: Vec<usize> = rendered.lines().map(display_width).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "narrow InfoCard border width mismatch: widths={widths:?}\n{rendered}"
        );
    }

    #[test]
    fn compute_responsive_widths_shrinks_wide_tables_to_fit_80_cols() {
        let cols = [
            Column::left("类型", 6),
            Column::left("标识", 14),
            Column::left("标题", 34),
            Column::left("UP主/主播", 16),
            Column::left("进度", 10),
            Column::left("观看时间", 16),
        ];
        // 原总宽 = 2 + (6+14+34+16+10+16) + 5*2 = 108 列
        let adapted = compute_responsive_widths(&cols, 80);
        let total = 2 + adapted.iter().sum::<usize>() + (cols.len() - 1) * 2;
        assert_eq!(total, 80);
        assert_eq!(adapted[0], 6); // 窄列保持不变
    }

    #[test]
    fn ansi_width_truncation_and_selection_bg_never_slice_escapes() {
        use crossterm::style::Stylize;

        let styled = format!(
            " {} {} {}",
            "QwerProg".with(BILI_PINK).bold(),
            "[UP]".with(BILI_CYAN).bold(),
            "这是一段很长的中文测试内容用于验证ANSI截断".dark_grey()
        );

        let full_w = display_width_ansi(&styled);
        assert_eq!(
            full_w,
            display_width(" QwerProg [UP] 这是一段很长的中文测试内容用于验证ANSI截断")
        );

        let truncated = truncate_ansi_to_width(&styled, 24);
        assert!(display_width_ansi(&truncated) <= 24);
        assert!(truncated.contains('…'));
        assert!(truncated.ends_with("\x1b[0m"));
        assert!(!truncated.contains('\u{FFFD}'));

        let bg = "\x1b[48;2;46;52;68m";
        let highlighted = apply_selection_bg(&styled, 30, bg);
        assert!(highlighted.starts_with(bg));
        assert!(highlighted.ends_with("\x1b[0m"));
        assert_eq!(display_width_ansi(&highlighted), 30);
        assert!(highlighted.contains(&format!("\x1b[0m{bg}")));
    }

    #[test]
    fn ansi_width_and_truncation_account_for_sixel_kitty_and_iterm2_graphics() {
        let sixel = "哈哈\x1b[s\x1bP0;1;0q\"1;1;20;20#1;2;100;0;0#1~!\x1b\\\x1b[u\x1b[2C真棒";
        assert_eq!(display_width_ansi(sixel), 10); // 4 + 2 + 4

        let sixel_bg = "哈哈\x1b[s  \x1b[u\x1bP0;1;0q\"1;1;20;20\x1b\\\x1b[u\x1b[2C真棒";
        assert_eq!(display_width_ansi(sixel_bg), 10);

        let sixel_ph = "哈哈\x1b[s\x1b[8m🥺\x1b[28m\x1b[u\x1bP0;1;0q\"1;1;20;20\x1b\\\x1b[u\x1b[2C真棒";
        assert_eq!(display_width_ansi(sixel_ph), 10);

        let kitty_multi = "哈哈\x1b_Ga=T,f=100,c=2,r=1,q=2,m=1;AAAA\x1b\\\x1b_Gq=2,m=0;BBBB\x1b\\真棒";
        assert_eq!(display_width_ansi(kitty_multi), 10);

        let iterm = "哈哈\x1b]1337;File=inline=1;width=2;height=1:AAAA\x07真棒";
        assert_eq!(display_width_ansi(iterm), 10);

        // 截断至 6 列（目标内容宽 5）："哈哈"(4) + 图形(2) > 5，必须整体跳过图形，绝不撕裂转义序列
        for line in [sixel, sixel_bg, sixel_ph, kitty_multi, iterm] {
            let t6 = truncate_ansi_to_width(line, 6);
            assert_eq!(display_width_ansi(&t6), 5);
            assert!(!t6.contains("\x1bP") && !t6.contains("\x1b_G") && !t6.contains("\x1b]1337"));
            assert!(t6.ends_with('…'));

            // 截断至 7 列（目标内容宽 6）：完整保留图形 + "…"
            let t7 = truncate_ansi_to_width(line, 7);
            assert_eq!(display_width_ansi(&t7), 7);
            assert!(t7.ends_with('…'));
        }

        // 选中高亮背景条宽度必须严格等于 cols
        let bg = "\x1b[48;2;46;52;68m";
        let hi = apply_selection_bg(sixel_ph, 20, bg);
        assert_eq!(display_width_ansi(&hi), 20);
    }

    #[test]
    fn info_card_and_cell_preserve_uniform_width_with_sixel_emotes() {
        use crate::ui::emote::encode::tests::make_test_png;
        use crate::ui::emote::{CellPixelSize, EmoteProtocol, EmoteStore};
        use std::sync::Arc;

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
        let url = "https://example.com/doge.png";
        store.seed_raw_png(url, &make_test_png(32, 32));
        let renderer = EmoteRenderer::with_store(store);
        let map = HashMap::from([("[doge]".to_string(), url.to_string())]);

        let cell = Cell::plain("哈哈[doge]吃瓜").with_emotes(map.clone());
        let (padded, has_sixel) =
            cell.render_padded_with_emotes(14, Align::Left, false, Some(&renderer));
        assert!(has_sixel);
        assert_eq!(display_width_ansi(&padded), 14);

        let card = InfoCard::new("💬 根评论详情")
            .add_plain_row("作者", "测试用户")
            .add_row("内容", Cell::plain("太强了[doge]支持").with_emotes(map));
        let rendered = card.render_with_emotes(80, false, Some(&renderer));
        // 含 Sixel 的行前应自动插入 \n\x1b[1A，去除该预留控制符后每行视觉宽度必须完全一致
        let normalized = rendered.replace(SIXEL_LINE_RESERVE, "");
        let widths: Vec<usize> = normalized.lines().map(display_width_ansi).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "InfoCard with Sixel border width mismatch: widths={widths:?}\n{rendered}"
        );
        assert!(rendered.contains(SIXEL_LINE_RESERVE));

        // 含 CRLF 的表格单元格与 InfoCard 均不得泄漏原始 \r 或破坏单行/边框对齐
        let crlf_cell = Cell::plain("第一行\r\n[doge]\t尾").with_emotes(
            HashMap::from([("[doge]".to_string(), url.to_string())]),
        );
        let (crlf_padded, crlf_sixel) =
            crlf_cell.render_padded_with_emotes(20, Align::Left, false, Some(&renderer));
        assert!(crlf_sixel);
        assert!(!crlf_padded.contains('\r') && !crlf_padded.contains('\n'));
        assert_eq!(display_width_ansi(&crlf_padded), 20);

        let crlf_card = InfoCard::new("💬 根评论详情")
            .add_plain_row("作者", "测试用户")
            .add_row(
                "内容",
                Cell::plain("第一行[doge]\r\n第二行[doge]")
                    .with_emotes(HashMap::from([("[doge]".to_string(), url.to_string())])),
            );
        let crlf_rendered = crlf_card.render_with_emotes(80, false, Some(&renderer));
        assert!(!crlf_rendered.contains('\r'));
        let crlf_norm = crlf_rendered.replace(SIXEL_LINE_RESERVE, "");
        let crlf_widths: Vec<usize> = crlf_norm.lines().map(display_width_ansi).collect();
        assert!(
            crlf_widths.windows(2).all(|w| w[0] == w[1]),
            "CRLF InfoCard border mismatch: widths={crlf_widths:?}\n{crlf_rendered}"
        );
    }

    #[test]
    fn unterminated_multibyte_utf8_escape_sequences_never_panic() {
        for malformed in [
            "\x1b_G测试",
            "前\x1b_Ga=T,c=2,m=1;中文",
            "\x1bP0;1;0q中文",
            "\x1b]1337;File=inline=1:中文",
            "\x1b]",
            "\x1b_",
            "\x1b[38",
        ] {
            let _ = display_width_ansi(malformed);
            let _ = truncate_ansi_to_width(malformed, 4);
            let _ = apply_selection_bg(malformed, 8, "\x1b[48;2;46;52;68m");
        }
    }
}
