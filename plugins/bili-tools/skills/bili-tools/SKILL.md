---
name: bili-tools
description: >-
  Operate Bilibili via the `bit` CLI (bili-tools). Use when the user asks to
  inspect, search, summarize, download, or upload Bilibili videos or bangumi/PGC,
  upload/list/delete subtitle tracks, read or post comments and sub-replies,
  manage favorites, watch-later, or watch history, check user
  profiles/dynamics/rankings, or manage Bilibili live streams, danmaku, and
  24/7 recording.
---

# Bilibili CLI (`bit`) Skill

Use the `bit` command-line tool with `--json` to interact with Bilibili safely and deterministically.

## Pre-Flight Check

1. Verify `bit` is installed:
   ```bash
   command -v bit || cargo install --git https://github.com/qwerprog/bili-tools
   ```
2. Discover the exact CLI schema if unsure of a flag:
   ```bash
   bit --json --help
   ```
3. Check authentication state before any account-scoped or write operation:
   ```bash
   bit --json auth status
   ```
   - If `is_login` is `false` for a login-required action, instruct the user to run `bit auth login` interactively (QR scan cannot run inside non-TTY `--json`).

## Common Workflows

### 1. Resolve Any Link, ID, or Short URL
```bash
bit --json resolve "https://b23.tv/pigt3PQ"
```

### 2. Summarize or Inspect a Video / Bangumi (`BV`/`av`/`ep`/`ss`/`md`)
```bash
bit --json video info BV1SLyfzGEiL
bit --json video summary BV1SLyfzGEiL
bit --json video subtitle BV1SLyfzGEiL --format srt -o sub.srt
bit --json video tags BV1SLyfzGEiL
```

### 3. Read Comments & Sub-Replies ("楼中楼")
```bash
# Clean structured JSON (strips avatar/sailing/vip widget bloat; pass --raw for untouched upstream JSON):
bit --json video comments BV1SLyfzGEiL --sort hot --page 1
# Expand sub-replies under a root comment RPID:
bit --json video comments BV1SLyfzGEiL --root <RPID> --page 1
# Interactive TUI comment browser (TTY only, no --json):
bit video comments BV1SLyfzGEiL -i
# Post a comment (optionally attach up to 9 local jpg/png/gif/webp images with -i/--image):
bit --json video comment post BV1SLyfzGEiL "Nice" --image shot1.png --image shot2.jpg
```

### 4. Download Video, Audio, Danmaku, or Sidecars
```bash
# Full muxed MP4 with danmaku (.ass), subtitle, and cover:
bit --json video download BV1SLyfzGEiL -p 1 -Q 1080p60 -e h264 --danmaku --subtitle --cover
# Audio-only (.flac):
bit --json video download BV1SLyfzGEiL --audio-only -o audio.flac
```

### 5. Search, Rankings, User Profiles & Feeds
```bash
# Prefer --compact with --json for video search screening (single-line JSON keeping pagination, partition, and core stats):
bit --json search video "Rust" --order click --compact
bit --json search hot --limit 20
bit --json rank popular --page 1 --page-size 20
bit --json user info [UID]
bit --json feed --type video
```

### 6. Live Streaming, Danmaku & Recording
```bash
bit --json live info 76
bit --json live stream 76 -Q 10000
# Direct domestic mode (-D) bypasses local proxy/TUN for live start/stop:
bit -D live start -a 372 -s
bit --json -D live stop -y
# Record stream + time-synced .ass danmaku (24/7 watch mode with -w):
bit live record 76 --danmaku -w -o live.flv
```

### 7. Upload & Studio Management (Confirm Before Running)
```bash
bit --json video studio ls
bit --json video topics --tid 231 --activity-only
# upload requires --tid and --tag; upload/append/replace/edit all need -y in --json mode (only after the user confirms):
bit --json -y video upload demo.mp4 --title "标题" --tid 171 --tag "工具,CLI" --topic "活动话题名"
bit --json -y video append <BVID> part2.mp4
# Replace part 1's video file in place (keeps BV & stats; optional new title; re-review required):
bit --json -y video replace <BVID> new.mp4 -p 1 -t "新标题"
# Edit existing archive metadata (preserves unspecified fields & video parts):
bit --json -y video edit <BVID> --topic "活动话题名" --cover43 cover-4x3.png
```

### 8. Subtitle Track Management (Confirm Writes First)
```bash
# Convert a local SRT to BCC and submit it to one part (adds a new version):
bit --json video subtitle-upload BV1SLyfzGEiL sub.zh.srt --lang zh -p 1
# Save as draft, or verify the conversion offline (zero network requests):
bit --json video subtitle-upload BV1SLyfzGEiL sub.zh.srt --lang zh --draft
bit --json video subtitle-upload BV1SLyfzGEiL sub.zh.srt --lang zh --dry-run
# Large batches: skip the post-submit author/list poll, then verify with subtitle-list
bit --json video subtitle-upload BV1SLyfzGEiL sub.zh.srt --lang zh -p 1 --no-verify
# List subtitle tracks for a part, or for the whole account:
bit --json video subtitle-list BV1SLyfzGEiL -p 1 --status all
bit --json video subtitle-list --status deleted
# Delete tracks (soft delete; non-interactive/--json requires -y):
bit --json -y video subtitle-delete BV1SLyfzGEiL --id <SUBTITLE_ID> -p 1
```
- `--lang` accepts base ISO codes only (`en`, `zh`, `zh-Hant`, `ja`, `ko`); `zh-Hans` / `zh-CN` / `en-US` are normalized before upload.
- Uploading adds a **new version** for `(cid, lang)`; older versions remain and stay visible in the list.
- Review takes a few minutes: logged-in queries see the track immediately, anonymous playback only after approval.
- Delete is soft: the entry first flips to `status=4` (visible for a short while), then the server drops it from the list. Use `subtitle-list --status deleted` right after deletion to audit.

## Detailed Reference

For complete command trees, output template tokens, quality/codec aliases, upload lines, and error kinds, read [commands.md](./references/commands.md).
