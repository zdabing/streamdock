# Design System: StreamDock Native Media Engine

**Project ID:** `1100034884286152812`  
**Design System Asset:** `assets/0317ca45b8ab437bb5baa03d168b3145`  
**Target Platform:** Responsive Native-Feeling Web App (Desktop-first PC + Touch-optimized Mobile)  
**Implementation Stack:** Vue 3 + Pure Semantic CSS Custom Properties (No Tailwind / No External Font CDN)

---

## 1. Visual Theme & Atmosphere

StreamDock adopts an **Apple-native minimalist utility** aesthetic inspired by macOS Sequoia and iOS Human Interface Guidelines. The atmosphere is **airy, crisp, restrained, and tactile** — balancing developer-grade telemetry density (multi-threaded HLS segment counts, real-time bitrates, FFmpeg merge progress, and Emby NFO metadata status) with calm, fatigue-free visual clarity.

- **Pure Utility, Zero Clutter:** Replaces competing dual-skin themes and redundant double headers with one unified, timeless native design language supporting **Light**, **Dark**, and **System** appearance modes.
- **Hairline Precision over Heavy Shadows:** Structural boundaries rely on crisp 1px hairline borders and tonal surface stepping rather than thick drop shadows or decorative gradients.
- **Tactile Hierarchy:** Interactive surfaces respond with subtle tonal shifts, continuous-curvature corners, and focused System Blue halos, giving browser-based workflows the solidity of a native desktop/mobile app.

---

## 2. Color Palette & Roles

Every color is defined semantically for both **Light Mode** (default) and **Dark Mode** (`[data-theme="dark"]`).

### Surface & Canvas Layers

| Descriptive Name | Light Hex | Dark Hex | Functional Role |
| :--- | :--- | :--- | :--- |
| **Cool Pearl Canvas** / **Obsidian Base** | `#F5F5F7` | `#111215` | Root application canvas behind elevated cards and panels |
| **Frosted Alabaster** / **Charcoal Frost** | `#FBFBFD` | `#181A1F` | Fixed desktop sidebar, mobile sticky header, and translucent bottom tab bar (`backdrop-filter: blur(20px)`) |
| **Pure Crisp White** / **Elevated Slate** | `#FFFFFF` | `#1F2229` | Primary task cards, modal sheets, drawers, and active segmented pills |
| **Whisper Well** / **Recessed Graphite** | `#EEEEF0` | `#2A2D36` | Segmented control tracks, subtle badge wells, and recessed input/code containers |
| **Hairline Mist** / **Subtle Divider** | `#E5E5EA` | `#2E323D` | 1px panel separators, card perimeters, and input borders |
| **Row Hairline** / **Inner Seam** | `#F2F2F5` | `#262932` | Ultra-subtle horizontal dividers between list rows |

### Text & Ink Hierarchy

| Descriptive Name | Light Hex | Dark Hex | Functional Role |
| :--- | :--- | :--- | :--- |
| **Deep Ink Charcoal** / **Pure Snow** | `#1D1D1F` | `#F5F5F7` | Page titles, task filenames, primary metric values, and active control labels |
| **Neutral Slate** / **Silver Mist** | `#6E6E73` | `#A1A1A6` | Domain hosts, metadata labels, subtitles, and inactive tab labels |
| **Soft Graphite** / **Muted Ash** | `#86868B` | `#6E6E73` | Timestamps, secondary hints, placeholders, and disabled iconography |

### Semantic & Protocol Accents

| Descriptive Name | Light Hex | Dark Hex | Soft Tint Fill | Functional Role |
| :--- | :--- | :--- | :--- | :--- |
| **Apple System Blue** | `#007AFF` | `#0A84FF` | `rgba(0, 122, 255, 0.10)` | Primary CTAs, active sidebar pill, HLS badges, download progress fill, focus rings |
| **Deep Royal Blue** (Hover) | `#0058BC` | `#409CFF` | `rgba(0, 88, 188, 0.14)` | Primary button hover/active state and high-contrast link text |
| **Protocol Indigo** | `#5856D6` | `#5E5CE6` | `rgba(88, 86, 214, 0.10)` | Direct file (`MP4`, `MKV`, `MP3`) protocol badges and secondary technical indicators |
| **Operational Mint** | `#34C759` | `#30D158` | `rgba(52, 199, 89, 0.12)` | Online server status dot, completed progress tracks, and `NFO 已生成` badges |
| **Pipeline Amber** | `#FF9500` | `#FF9F0A` | `rgba(255, 149, 0, 0.12)` | FFmpeg merging progress, RSS unread accents, and warning notices |
| **Alert Crimson** | `#FF3B30` | `#FF453A` | `rgba(255, 59, 48, 0.10)` | Failed segments, retry banners, offline alerts, and destructive confirmations |

---

## 3. Typography Rules

Zero external font CDNs are loaded; typography uses native system fonts for instant rendering and authentic OS harmony.

- **Interface Sans Stack:** `-apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", system-ui, sans-serif`
- **Telemetry & Code Mono Stack:** `"SF Mono", ui-monospace, Menlo, Consolas, monospace`
- **Tabular Numerals (Mandatory):** All real-time metrics (speeds `18.4 MB/s`, progress `68%`, segment counts `412/605`, file sizes `1.24 GB`, ETA `01:42`) MUST apply `font-variant-numeric: tabular-nums` to eliminate layout jitter during live WebSocket updates.

### Type Scale

| Token | Size / Line-Height | Weight | Tracking | Usage |
| :--- | :--- | :--- | :--- | :--- |
| `headline-lg` | `22px / 28px` | `600` (Semibold) | `-0.015em` | Workspace page titles, large KPI metric numbers |
| `headline-md` | `17px / 22px` | `600` (Semibold) | `-0.01em` | Modal titles, section card headers, RSS source title |
| `headline-sm` | `15px / 20px` | `600` (Semibold) | `0` | Sub-card headings, empty-state titles |
| `body-md` | `14px / 20px` | `500` / `400` | `0` | Task filenames, RSS item titles, primary form copy |
| `body-sm` | `13px / 18px` | `400` | `0` | Metadata rows, descriptions, helper copy |
| `label-md` | `12px / 16px` | `500` | `0` | Buttons, segmented controls, toolbar actions, table captions |
| `label-sm` | `11px / 14px` | `600` | `+0.02em` | Protocol pills (`HLS`, `MP4`, `VTT`), status badges, unread counters |
| `data-mono` | `12px / 16px` | `500` | `0` | Speeds, URLs, headers textareas, segment indices |

---

## 4. Component Stylings

### Elevation & Depth
- **Level 0 (Canvas):** Flat Cool Pearl Canvas (`#F5F5F7`), no shadow.
- **Level 1 (Sidebar & Static Panels):** Frosted Alabaster (`#FBFBFD`) or Pure White (`#FFFFFF`) with `1px solid #E5E5EA`, no shadow.
- **Level 2 (Cards & Task Containers):** Pure White (`#FFFFFF`), `1px solid #E5E5EA`, whisper-soft dual-stage shadow: `0 1px 2px rgba(0, 0, 0, 0.03), 0 4px 12px rgba(0, 0, 0, 0.02)`.
- **Level 3 (Popovers & Drawers):** Pure White (`#FFFFFF`), `1px solid rgba(0, 0, 0, 0.08)`, diffused shadow: `0 8px 28px rgba(0, 0, 0, 0.08)`.
- **Level 4 (Modal Sheets):** Pure White (`#FFFFFF`), backdrop `rgba(0, 0, 0, 0.28)` with `backdrop-filter: blur(6px)`, shadow: `0 0 0 1px rgba(0, 0, 0, 0.06), 0 20px 48px rgba(0, 0, 0, 0.16)`.

### Buttons
- **Primary Action:** Apple System Blue (`#007AFF`) fill, white text, softly rounded corners (`10px`), height `36px` (desktop) / `44px` (mobile primary CTA), subtle inner top highlight (`inset 0 1px 0 rgba(255,255,255,0.18)`).
- **Secondary Action:** Pure White (`#FFFFFF`) fill, `1px solid #E5E5EA`, Deep Ink Charcoal (`#1D1D1F`) text, `10px` radius; hover shifts surface to `#F5F5F7`.
- **Ghost Icon Button:** `32px × 32px` (desktop) / `40px × 40px` (mobile), `8px` radius, transparent resting state, `#EEEEF0` hover state.
- **Destructive Action:** Soft Alert Crimson tint (`rgba(255, 59, 48, 0.10)`) with `#FF3B30` text for inline triggers; solid `#FF3B30` with white text for modal confirmation buttons.

### Cards & Containers
- **Primary Workspace Panels:** Generously rounded corners (`16px`), Pure White (`#FFFFFF`), `1px solid #E5E5EA`, Level 2 elevation.
- **Metric / Telemetry Cards:** Smoothly rounded corners (`14px`), compact vertical height (`88px–96px`), subtle interactive ring (`0 0 0 2px rgba(0, 122, 255, 0.22)`) when selected as an active filter.
- **Task Rows:** Generous internal padding (`16px 20px`), separated by 1px Row Hairline (`#F2F2F5`); failed tasks receive a subtle `3px` left Alert Crimson accent bar and a 3% crimson background tint.

### Inputs & Forms
- **Text Inputs & Selects:** Height `36px` (desktop) / `42px` (mobile), `10px` radius, Pure White (`#FFFFFF`), `1px solid #E5E5EA`. Focus state transitions border to `#007AFF` with a 3px soft glow ring (`0 0 0 3px rgba(0, 122, 255, 0.20)`).
- **Search Input:** Pill-shaped (`9999px`) or softly rounded (`10px`) with `#EEEEF0` resting background transitioning to Pure White on focus.

### Segmented Controls & Badges
- **Segmented Control:** Recessed `#EEEEF0` container (`padding: 3px`, `radius: 10px`); active tab elevates to Pure White (`#FFFFFF`, `radius: 8px`) with crisp micro-shadow (`0 1px 2px rgba(0, 0, 0, 0.08)`).
- **Protocol & Status Pills:** Fully pill-shaped (`9999px`), `2px 8px` padding, `11px` semibold text using the semantic 10%–12% tint fills defined in Section 2.

### Progress Bars & Segment Matrix
- **Linear Progress Track:** `6px` height, pill-shaped (`9999px`), `#EEEEF0` track. Fill uses `#007AFF` (downloading), `#FF9500` (FFmpeg merging), `#34C759` (completed), or split `#007AFF` + `#FF3B30` segment marker (partial failure).
- **HLS Segment Inspector Grid:** Compact `32px × 28px` rounded (`6px`) tiles in a responsive grid (100 segments/page), color-coded by status (Mint = Done, Blue = Downloading, Crimson = Failed, Neutral = Pending) with selected focus ring for single-segment diagnostics.

### System States (Complete Coverage)
- **Onboarding / Empty State:** Centered calm icon badge in a soft tinted squircle (`56px`), clear title, 1-sentence explanation, and up to 2 direct action buttons (e.g., `+ 新建下载` + `网页媒体提取` or `添加 RSS 订阅源`).
- **Loading / Skeleton State:** Soft horizontal shimmer bars (`#EEEEF0` → `#F7F7F9` → `#EEEEF0`) matching actual task/RSS card proportions; no jarring layout shifts.
- **Offline / Reconnecting Banner:** Inline soft Amber/Crimson slim banner at the top of the workspace with a 1-click `重新连接` button.
- **Auth Login Sheet:** Centered frosted modal sheet (`400px` max-width) with StreamDock icon, password field, and "记住登录状态" toggle.

---

## 5. Layout Principles & Responsive Adaptation

Built on an **8px baseline grid** (4px micro-steps for badges and dense telemetry).

### Desktop (`>= 1280px`)
- **Two-Pane Native App Shell:** Fixed left sidebar (`232px`, Frosted Alabaster `#FBFBFD`) + fluid main workspace (`1fr`, max content width `1280px` centered with `24px` outer padding).
- **RSS Master-Detail:** Inside the main workspace, a 2-column split (`280px` source list + fluid item stream).
- **Task Detail Inspector:** Slides in from the right as a `460px` native inspector drawer without losing list context.
- **Telemetry Strip:** 4 equal columns (`repeat(4, minmax(0, 1fr))`) with `14px` gutter.

### Tablet / Compact Desktop (`834px – 1279px`)
- Sidebar collapses smoothly into a compact `68px` icon rail with tooltips (or collapsible drawer).
- Telemetry strip adapts to `2 × 2` grid; RSS master-detail narrows source column to `240px`.

### Mobile (`<= 833px`)
- **Single-Column Ergonomic Layout:** Desktop sidebar hides completely; replaced by a **sticky compact top bar** (`52px`, brand + online dot + live speed pill + theme toggle) and a **sticky translucent iOS bottom tab bar** (`58px + env(safe-area-inset-bottom)`) with 5 thumb-zone destinations (`任务`, `订阅`, prominent `+ 新建`, `刮削`, `设置`).
- **Touch Targets:** All primary buttons, checkboxes, and action icons enforce a minimum `40px–44px` tap area.
- **RSS Mobile Flow:** Master-detail switches between Source List and Feed Items with a native top `← 返回订阅源` back bar.
- **Modals & Drawers:** Automatically convert into bottom-anchored mobile sheets (`border-radius: 20px 20px 0 0`) with generous safe-area bottom padding.
