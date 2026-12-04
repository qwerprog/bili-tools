use super::encode::{SIXEL_LINE_RESERVE, with_sixel_placeholder};
use crate::utils::string::display_width;
use crossterm::style::{Color, Stylize};
use unicode_width::UnicodeWidthChar;

/// 单个图形内联表情在终端中的固定显示列宽（2 列 × 1 行，与 1 个中文汉字等宽）
pub const GRAPHIC_EMOTE_DISPLAY_WIDTH: usize = 2;

/// 为 Sixel 内联表情挑选严格的单个宽字符（显示宽度恒为 2、无 VS16 变体选择符）作为隐身占位字符，
/// 既能让终端鼠标划选覆盖到行尾表情，也能在复制到剪贴板时保留贴近语义的 Emoji。
pub fn sixel_placeholder_for_emote(name: &str) -> char {
    let inner = name
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(name.trim())
        .trim();
    let lower = inner.to_ascii_lowercase();

    if lower.contains("doge") || inner.contains("狗头") {
        return '🐶';
    }
    match inner {
        "笑哭" | "喜极而泣" => '😂',
        "委屈" | "酸了" | "可怜" => '🥺',
        "吃瓜" => '🍉',
        "大笑" | "偷笑" | "奸笑" | "哈哈" => '😄',
        "大哭" | "哭泣" | "泪目" | "流泪" => '😭',
        "微笑" | "妙啊" | "脸红" | "害羞" => '🙂',
        "支持" | "赞" | "点赞" | "给力" | "强" => '👍',
        "思考" | "疑惑" | "黑人问号" | "问号" => '🤔',
        "滑稽" | "斜眼笑" => '😏',
        "藏狐" => '🦊',
        "三花猫" | "猫" | "猫咪" => '🐱',
        "给心心" | "爱心" | "比心" => '💖',
        "鼓掌" | "打call" => '👏',
        "生气" | "抓狂" | "发怒" => '😡',
        "惊讶" | "吃惊" | "吓" | "震惊" => '😱',
        "干杯" => '🍻',
        "抱抱" => '🤗',
        "辣眼睛" | "捂脸" => '🙈',
        "墨镜" | "酷" => '😎',
        "星星眼" | "喜欢" | "花痴" => '🤩',
        "玫瑰" | "花" => '🌹',
        "火" | "热" => '🔥',
        _ if lower == "ok" => '👌',
        _ => '😀',
    }
}

/// 文本降级模式（`--emote=text` / SSH / 缺失 URL）下 `[doge]` 的 ANSI 高亮颜色
pub const EMOTE_FALLBACK_COLOR: Color = Color::Yellow;

/// 原始文本拆解出的词法片段（尚未查表解析）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawToken<'a> {
    Text(&'a str),
    Bracket(&'a str),
}

const MAX_EMOTE_TOKEN_CHARS: usize = 32;

/// 线性扫描解析 B 站 `[表情名]` 候选标记，零正则引擎开销、UTF-8 边界安全。
///
/// 规则：
/// - 匹配 `[...]` 且内部非空、字符数 `<= 32`、不含 `[` `]` `\n` `\r` `\t` 或控制字符
/// - 嵌套如 `[[doge]]` 时，外层 `[` 保留为普通文本，内层 `[doge]` 正常匹配
/// - 未闭合如 `[doge` 或空括号 `[]` 保留为普通文本
pub fn parse_emote_tokens(input: &str) -> Vec<RawToken<'_>> {
    if input.is_empty() {
        return Vec::new();
    }
    if !input.contains('[') || !input.contains(']') {
        return vec![RawToken::Text(input)];
    }

    let mut tokens: Vec<RawToken<'_>> = Vec::new();
    let bytes = input.as_bytes();
    let mut text_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'[' {
            let open = i;
            let mut j = open + 1;
            let mut char_count = 0usize;
            let mut matched_end: Option<usize> = None;

            while j < bytes.len() {
                let ch = input[j..].chars().next().unwrap();
                if ch == ']' {
                    if char_count > 0 {
                        matched_end = Some(j + 1);
                    }
                    break;
                }
                if ch == '[' || ch == '\n' || ch == '\r' || ch == '\t' || ch.is_control() {
                    break;
                }
                char_count += 1;
                if char_count > MAX_EMOTE_TOKEN_CHARS {
                    break;
                }
                j += ch.len_utf8();
            }

            if let Some(end) = matched_end {
                if open > text_start {
                    push_raw_text(&mut tokens, &input[text_start..open]);
                }
                tokens.push(RawToken::Bracket(&input[open..end]));
                i = end;
                text_start = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    if text_start < bytes.len() {
        push_raw_text(&mut tokens, &input[text_start..]);
    }

    tokens
}

fn push_raw_text<'a>(tokens: &mut Vec<RawToken<'a>>, slice: &'a str) {
    if !slice.is_empty() {
        tokens.push(RawToken::Text(slice));
    }
}

/// 将单行表格/流式文本中的 `\r\n`、`\r`、`\n`、`\t` 统一折叠为空格，防止破坏单行对齐与 Sixel 行预留
pub fn sanitize_single_line_text(input: &str) -> String {
    if !input.contains(['\r', '\n', '\t']) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut prev_cr = false;
    for ch in input.chars() {
        match ch {
            '\r' => {
                out.push(' ');
                prev_cr = true;
            }
            '\n' => {
                if !prev_cr {
                    out.push(' ');
                }
                prev_cr = false;
            }
            '\t' => {
                out.push(' ');
                prev_cr = false;
            }
            _ => {
                out.push(ch);
                prev_cr = false;
            }
        }
    }
    out
}

/// 解析后的逻辑渲染片段（带精确显示宽度语义）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSegment {
    /// 普通文本（按 `display_width` 计算列宽，沿用所在行样式）
    Text(String),
    /// 图形内联表情（严格占据 `2` 列宽 × `1` 行高，`placeholder` 为 Sixel 隐身划选占位宽字符）
    Graphic {
        seq: String,
        is_sixel: bool,
        placeholder: char,
    },
    /// 降级文本表情（`--emote=text` / SSH / URL 缺失 / 图片解码失败，按 `display_width` 计算列宽）
    FallbackEmote(String),
}

impl ResolvedSegment {
    pub fn display_width(&self) -> usize {
        match self {
            Self::Text(s) | Self::FallbackEmote(s) => display_width(s),
            Self::Graphic { .. } => GRAPHIC_EMOTE_DISPLAY_WIDTH,
        }
    }
}

/// 已经完成换行或截断、并渲染为最终终端字符串的单行结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedLine {
    pub text: String,
    pub visual_width: usize,
    pub has_sixel: bool,
}

impl RenderedLine {
    /// 为滚动标准输出拼接前缀，并在包含 Sixel 表情的行首预留 `\n\x1b[1A` 防止底行滚屏偏移
    pub fn into_scrolling_line(self, prefix: &str) -> String {
        if self.has_sixel {
            format!("{SIXEL_LINE_RESERVE}{prefix}{}", self.text)
        } else {
            format!("{prefix}{}", self.text)
        }
    }
}

/// 计算解析后片段序列的总显示列宽（图形表情按 2 列计，文本/降级表情按 `unicode-width` 计）
pub fn segments_display_width(segments: &[ResolvedSegment]) -> usize {
    segments.iter().map(ResolvedSegment::display_width).sum()
}

/// 按终端显示列宽对含内联表情的片段序列自动换行：
/// - 保留原文 `\n` 硬换行
/// - 每个图形内联表情视为不可拆分的 `2` 列原子单元，确保光标保存/恢复绝不跨行错位
/// - 每行总显示宽度严格 `<= max_width`（`max_width` 至少夹紧到 2）
pub fn wrap_resolved_segments(
    segments: &[ResolvedSegment],
    max_width: usize,
) -> Vec<Vec<ResolvedSegment>> {
    let max_width = max_width.max(GRAPHIC_EMOTE_DISPLAY_WIDTH);
    let mut lines: Vec<Vec<ResolvedSegment>> = Vec::new();
    let mut cur: Vec<ResolvedSegment> = Vec::new();
    let mut cur_w = 0usize;

    let flush_line = |lines: &mut Vec<Vec<ResolvedSegment>>,
                      cur: &mut Vec<ResolvedSegment>,
                      cur_w: &mut usize| {
        lines.push(std::mem::take(cur));
        *cur_w = 0;
    };

    for seg in segments {
        match seg {
            ResolvedSegment::Text(s) => {
                let mut first_part = true;
                for raw_line in s.split('\n') {
                    if !first_part {
                        flush_line(&mut lines, &mut cur, &mut cur_w);
                    }
                    first_part = false;
                    for raw_ch in raw_line.chars() {
                        if raw_ch == '\r' {
                            continue;
                        }
                        let ch = if raw_ch == '\t' { ' ' } else { raw_ch };
                        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                        if cur_w + cw > max_width && !cur.is_empty() {
                            flush_line(&mut lines, &mut cur, &mut cur_w);
                        }
                        if let Some(ResolvedSegment::Text(buf)) = cur.last_mut() {
                            buf.push(ch);
                        } else {
                            let mut buf = String::new();
                            buf.push(ch);
                            cur.push(ResolvedSegment::Text(buf));
                        }
                        cur_w += cw;
                    }
                }
            }
            ResolvedSegment::Graphic {
                seq,
                is_sixel,
                placeholder,
            } => {
                if cur_w + GRAPHIC_EMOTE_DISPLAY_WIDTH > max_width && !cur.is_empty() {
                    flush_line(&mut lines, &mut cur, &mut cur_w);
                }
                cur.push(ResolvedSegment::Graphic {
                    seq: seq.clone(),
                    is_sixel: *is_sixel,
                    placeholder: *placeholder,
                });
                cur_w += GRAPHIC_EMOTE_DISPLAY_WIDTH;
            }
            ResolvedSegment::FallbackEmote(raw) => {
                let w = display_width(raw);
                if w <= max_width {
                    if cur_w + w > max_width && !cur.is_empty() {
                        flush_line(&mut lines, &mut cur, &mut cur_w);
                    }
                    cur.push(ResolvedSegment::FallbackEmote(raw.clone()));
                    cur_w += w;
                } else {
                    // 极窄终端连 `[超长表情]` 本身都放不下时按字符折行，保持不溢出
                    for ch in raw.chars() {
                        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                        if cur_w + cw > max_width && !cur.is_empty() {
                            flush_line(&mut lines, &mut cur, &mut cur_w);
                        }
                        if let Some(ResolvedSegment::FallbackEmote(buf)) = cur.last_mut() {
                            buf.push(ch);
                        } else {
                            let mut buf = String::new();
                            buf.push(ch);
                            cur.push(ResolvedSegment::FallbackEmote(buf));
                        }
                        cur_w += cw;
                    }
                }
            }
        }
    }

    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }

    lines
}

/// 按显示列宽截断含内联表情的片段序列（超出 `max_width` 时在安全边界截断并附加 `…`，绝不截断转义序列）
pub fn truncate_resolved_segments(
    segments: &[ResolvedSegment],
    max_width: usize,
) -> Vec<ResolvedSegment> {
    if max_width == 0 {
        return Vec::new();
    }
    if segments_display_width(segments) <= max_width {
        return segments.to_vec();
    }

    let target = max_width.saturating_sub(1);
    let mut out: Vec<ResolvedSegment> = Vec::new();
    let mut used = 0usize;

    'outer: for seg in segments {
        match seg {
            ResolvedSegment::Text(s) => {
                let mut part = String::new();
                for ch in s.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + cw > target {
                        if !part.is_empty() {
                            out.push(ResolvedSegment::Text(part));
                        }
                        break 'outer;
                    }
                    part.push(ch);
                    used += cw;
                }
                if !part.is_empty() {
                    out.push(ResolvedSegment::Text(part));
                }
            }
            ResolvedSegment::Graphic {
                seq,
                is_sixel,
                placeholder,
            } => {
                if used + GRAPHIC_EMOTE_DISPLAY_WIDTH > target {
                    break 'outer;
                }
                out.push(ResolvedSegment::Graphic {
                    seq: seq.clone(),
                    is_sixel: *is_sixel,
                    placeholder: *placeholder,
                });
                used += GRAPHIC_EMOTE_DISPLAY_WIDTH;
            }
            ResolvedSegment::FallbackEmote(raw) => {
                let mut part = String::new();
                for ch in raw.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + cw > target {
                        if !part.is_empty() {
                            out.push(ResolvedSegment::FallbackEmote(part));
                        }
                        break 'outer;
                    }
                    part.push(ch);
                    used += cw;
                }
                if !part.is_empty() {
                    out.push(ResolvedSegment::FallbackEmote(part));
                }
            }
        }
    }

    out.push(ResolvedSegment::Text("…".to_string()));
    out
}

/// 将单行逻辑片段渲染为最终终端字符串，同时精确汇总显示列宽与是否含 Sixel 标志。
///
/// - 表情前后**绝不额外插入空格**，紧密衔接前后文字
/// - `style_text` 仅作用于普通文本片段，避免样式转义破坏图形序列
/// - 所有 Sixel 表情均前置隐身 2 列占位字符（`\x1b[8m<ch>\x1b[28m\x1b[u`），兼顾鼠标划选与 TUI 选中行透底背景
pub fn render_segments_line<F>(
    segments: &[ResolvedSegment],
    use_color: bool,
    _paint_sixel_bg: bool,
    mut style_text: F,
) -> RenderedLine
where
    F: FnMut(&str) -> String,
{
    let mut text = String::new();
    let mut visual_width = 0usize;
    let mut has_sixel = false;

    for seg in segments {
        match seg {
            ResolvedSegment::Text(s) => {
                visual_width += display_width(s);
                text.push_str(&style_text(s));
            }
            ResolvedSegment::Graphic {
                seq,
                is_sixel,
                placeholder,
            } => {
                visual_width += GRAPHIC_EMOTE_DISPLAY_WIDTH;
                if *is_sixel {
                    has_sixel = true;
                    text.push_str(&with_sixel_placeholder(seq, *placeholder));
                } else {
                    text.push_str(seq);
                }
            }
            ResolvedSegment::FallbackEmote(raw) => {
                visual_width += display_width(raw);
                if use_color {
                    text.push_str(&raw.as_str().with(EMOTE_FALLBACK_COLOR).to_string());
                } else {
                    text.push_str(raw);
                }
            }
        }
    }

    RenderedLine {
        text,
        visual_width,
        has_sixel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_emote_tokens_handles_adjacent_nested_utf8_and_malformed_brackets() {
        assert_eq!(
            parse_emote_tokens("你好[doge][笑哭]世界"),
            vec![
                RawToken::Text("你好"),
                RawToken::Bracket("[doge]"),
                RawToken::Bracket("[笑哭]"),
                RawToken::Text("世界"),
            ]
        );
        // 嵌套括号：外层 `[` 为普通文本，内层 `[doge]` 正常提取
        assert_eq!(
            parse_emote_tokens("[[doge]]"),
            vec![
                RawToken::Text("["),
                RawToken::Bracket("[doge]"),
                RawToken::Text("]"),
            ]
        );
        // 空括号、未闭合括号、含换行括号均保留为普通文本
        assert_eq!(parse_emote_tokens("[]"), vec![RawToken::Text("[]")]);
        assert_eq!(parse_emote_tokens("[doge"), vec![RawToken::Text("[doge")]);
        assert_eq!(
            parse_emote_tokens("[a\nb][吃瓜]"),
            vec![RawToken::Text("[a\nb]"), RawToken::Bracket("[吃瓜]")]
        );
        // 超过 32 字符的普通长方括号描述不误判为表情
        let long_bracket = format!("[{}]", "长".repeat(33));
        assert_eq!(
            parse_emote_tokens(&long_bracket),
            vec![RawToken::Text(long_bracket.as_str())]
        );
    }

    #[test]
    fn wrap_counts_graphic_emote_as_width_2_and_never_splits_across_lines() {
        let segs = vec![
            ResolvedSegment::Text("一二三四".to_string()), // width 8
            ResolvedSegment::Graphic {
                seq: "\x1b[sSIXEL\x1b[u\x1b[2C".to_string(),
                is_sixel: true,
                placeholder: '🐶',
            }, // width 2 -> total 10
            ResolvedSegment::Text("五".to_string()), // width 2 -> wraps to line 2
        ];

        // max_width = 10：前 8 列汉字 + 2 列图形刚好塞满第 1 行，"五" 换到第 2 行
        let lines_10 = wrap_resolved_segments(&segs, 10);
        assert_eq!(lines_10.len(), 2);
        assert_eq!(segments_display_width(&lines_10[0]), 10);
        assert_eq!(segments_display_width(&lines_10[1]), 2);

        // max_width = 9：8 + 2 = 10 > 9，因此图形必须整体移到第 2 行，绝不跨行错位
        let lines_9 = wrap_resolved_segments(&segs, 9);
        assert_eq!(lines_9.len(), 2);
        assert_eq!(segments_display_width(&lines_9[0]), 8);
        assert_eq!(segments_display_width(&lines_9[1]), 4);
        assert!(matches!(
            lines_9[1][0],
            ResolvedSegment::Graphic { is_sixel: true, .. }
        ));
    }

    #[test]
    fn render_line_adds_no_extra_spaces_and_prefixes_sixel_scroll_reserve_only_when_needed() {
        let segs = vec![
            ResolvedSegment::Text("哈哈".to_string()),
            ResolvedSegment::Graphic {
                seq: "\x1b[s\x1bP0;1;0q\"1;1;20;20\x1b\\\x1b[u\x1b[2C".to_string(),
                is_sixel: true,
                placeholder: '🐶',
            },
            ResolvedSegment::Text("吃瓜".to_string()),
        ];

        let rendered = render_segments_line(&segs, false, false, |s| s.to_string());
        assert_eq!(rendered.visual_width, 10); // 4 + 2 + 4
        assert!(rendered.has_sixel);
        // 表情紧贴前后文字，中间无额外空格，且内置隐身 2 列占位字符支持鼠标划选
        assert_eq!(
            rendered.text,
            "哈哈\x1b[s\x1b[8m🐶\x1b[28m\x1b[u\x1bP0;1;0q\"1;1;20;20\x1b\\\x1b[u\x1b[2C吃瓜"
        );
        let scrolling = rendered.into_scrolling_line("      ");
        assert!(scrolling.starts_with("\n\x1b[1A      哈哈\x1b[s\x1b[8m🐶\x1b[28m\x1b[u"));

        // 无 Sixel 的普通行不输出 \n\x1b[1A
        let plain = render_segments_line(
            &[ResolvedSegment::Text("纯文本".to_string())],
            false,
            false,
            |s| s.to_string(),
        );
        assert!(!plain.has_sixel);
        assert_eq!(plain.into_scrolling_line("  "), "  纯文本");
    }

    #[test]
    fn sixel_placeholders_are_strictly_two_columns_wide() {
        for name in [
            "[doge]",
            "[doge_金箍]",
            "[委屈]",
            "[笑哭]",
            "[吃瓜]",
            "[大笑]",
            "[大哭]",
            "[微笑]",
            "[支持]",
            "[思考]",
            "[滑稽]",
            "[藏狐]",
            "[三花猫]",
            "[给心心]",
            "[鼓掌]",
            "[生气]",
            "[惊讶]",
            "[OK]",
            "[干杯]",
            "[抱抱]",
            "[辣眼睛]",
            "[墨镜]",
            "[星星眼]",
            "[玫瑰]",
            "[火]",
            "[未知自定义表情]",
        ] {
            let ch = sixel_placeholder_for_emote(name);
            assert_eq!(
                UnicodeWidthChar::width(ch),
                Some(2),
                "placeholder {ch:?} for {name} must be strictly 2 columns wide"
            );
        }
        assert_eq!(sixel_placeholder_for_emote("[委屈]"), '🥺');
        assert_eq!(sixel_placeholder_for_emote("[doge]"), '🐶');
    }

    #[test]
    fn truncate_never_slices_graphic_emote_escape_sequence() {
        let segs = vec![
            ResolvedSegment::Text("测试".to_string()), // width 4
            ResolvedSegment::Graphic {
                seq: "\x1b_Ga=T,f=100,c=2,r=1,q=2,m=0;AAAA\x1b\\".to_string(),
                is_sixel: false,
                placeholder: '😀',
            }, // width 2 -> cumulative 6
            ResolvedSegment::Text("后续文字".to_string()), // width 8 -> cumulative 14
        ];

        // max_width = 6 -> target = 5 -> "测试"(4) + graphic(2) = 6 > 5，图形应整体省略，输出 "测试…" (width 5)
        let trunc6 = truncate_resolved_segments(&segs, 6);
        assert_eq!(segments_display_width(&trunc6), 5);
        assert!(!trunc6.iter().any(|s| matches!(s, ResolvedSegment::Graphic { .. })));

        // max_width = 7 -> target = 6 -> "测试"(4) + graphic(2) = 6 <= 6，完整保留图形 + "…" (width 7)
        let trunc7 = truncate_resolved_segments(&segs, 7);
        assert_eq!(segments_display_width(&trunc7), 7);
        assert!(trunc7.iter().any(|s| matches!(s, ResolvedSegment::Graphic { .. })));
    }

    #[test]
    fn wrap_strips_crlf_and_normalizes_tabs_without_corrupting_lines() {
        let segs = vec![
            ResolvedSegment::Text("第一行\tA\r\n第二行\r第三".to_string()),
            ResolvedSegment::Graphic {
                seq: "\x1b[sSIXEL\x1b[u\x1b[2C".to_string(),
                is_sixel: true,
                placeholder: '🐶',
            },
        ];
        let wrapped = wrap_resolved_segments(&segs, 40);
        assert_eq!(wrapped.len(), 2);
        let l0 = render_segments_line(&wrapped[0], false, false, |s| s.to_string());
        let l1 = render_segments_line(&wrapped[1], false, false, |s| s.to_string());
        assert_eq!(l0.text, "第一行 A");
        assert!(!l0.text.contains('\r') && !l0.text.contains('\t'));
        assert!(!l1.text.contains('\r'));
        assert!(l1.has_sixel);

        assert_eq!(sanitize_single_line_text("A\r\nB\rC\nD\tE"), "A B C D E");
    }
}
