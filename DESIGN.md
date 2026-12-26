# Design System: StreamDock Native Media Engine

**Project ID:** `1100034884286152812`  
**Design System Asset:** `assets/0317ca45b8ab437bb5baa03d168b3145`  
**Target Platform:** Responsive Native-Feeling Web App (Desktop-first PC + Touch-optimized Mobile) + ScriptCat Userscript (`v1.4.0`)  
**Implementation Stack:** Vue 3 + Pure Semantic CSS Custom Properties (`color-scheme` + `light-dark()`, Container Queries, Native Top-Layer `<dialog>` / `popover="manual"`, No Tailwind / No External Font CDN)

---

## 1. Visual Theme & Atmosphere

StreamDock adopts an **Apple-native minimalist utility** aesthetic inspired by macOS Sequoia and iOS Human Interface Guidelines, aligned with **Modern Web Guidance**. The atmosphere is **airy, crisp, restrained, and tactile** — balancing developer-grade telemetry density (multi-threaded HLS segment counts, real-time bitrates, FFmpeg merge progress, and Emby NFO metadata status) with calm, accessible visual clarity.

- **Native Color-Scheme Synchronization:** Declares `<meta name="color-scheme" content="light dark">` in `index.html` and maps root `color-scheme` via `:has(> head > meta[name="color-scheme"][content="dark"|"light"])` paired with `light-dark()` tokens — zero JS dependency for default OS theme matching and multi-tab sync via `storage` events.
- **WCAG AA Contrast & Forced Colors Ready:** All body/secondary/tertiary text achieves `>= 4.5:1` contrast, interactive control borders achieve `>= 3:1` (WCAG 1.4.11), and active/selected states include non-color shape indicators + `@media (forced-colors: active)` support.
- **Tactile & Motion-Safe Hierarchy:** Interactive controls provide clear hover, press, and `:focus-visible` outlines while honoring `@media (prefers-reduced-motion: reduce)`.

---

## 2. Color Palette & Roles

Every color token is defined once on `:root` via `light-dark(<light>, <dark>)` so Light, Dark, and System modes follow computed `color-scheme` automatically (and the ScriptCat Shadow DOM panel uses the exact same palette).

### Surface & Canvas Layers

| Token | Light Hex | Dark Hex | Functional Role |
| :--- | :--- | :--- | :--- |
| `--bg-canvas` | `#F5F5F7` | `#111215` | Root application canvas behind elevated cards and panels |
| `--bg-frost` | `rgb(251 251 253 / 0.88)` | `rgb(22 24 29 / 0.88)` | Sticky mobile header and translucent bottom tab bar (`backdrop-filter: blur(20px)`) |
| `--bg-sidebar` | `#FBFBFD` | `#15171C` | Fixed desktop sidebar rail |
| `--bg-card` | `#FFFFFF` | `#1C1E24` | Primary task cards, modal sheets, drawers, and active segmented pills |
| `--bg-well` | `#ECECEF` | `#272A33` | Segmented control tracks, subtle badge wells, and recessed tracks |
| `--border` | `#E2E2E8` | `#2D313D` | 1px panel/card perimeter dividers |
| `--border-control` | `#8A8A92` | `#6C7282` | WCAG 1.4.11 (`>= 3:1`) borders for inputs, selects, secondary buttons, and checkboxes |
| `--border-subtle` | `#EFEFF4` | `#262A34` | Ultra-subtle horizontal dividers between list rows |

### Text & Ink Hierarchy (`>= 4.5:1`)

| Token | Light Hex | Dark Hex | Functional Role |
| :--- | :--- | :--- | :--- |
| `--text-primary` | `#1D1D1F` | `#F5F5F7` | Page titles, task filenames, primary metric values, and active labels |
| `--text-secondary` | `#58585E` | `#B0B0B8` | Domain hosts, metadata labels, subtitles, and inactive tab labels |
| `--text-tertiary` | `#66666D` | `#8F8F99` | Timestamps, secondary hints, placeholders, and helper captions |

### Semantic & Protocol Accents

| Token | Light Hex | Dark Hex | Functional Role |
| :--- | :--- | :--- | :--- |
| `--accent` | `#0066D6` | `#52A9FF` | Links, active icons, HLS text badges, focus rings (`>= 4.98:1`) |
| `--accent-solid` | `#0066D6` | `#0B66D4` | Filled primary CTAs, active sidebar pill, `accent-color` (`>= 5.4:1` with white text) |
| `--indigo` | `#4A48C4` | `#9A98FF` | Direct file (`MP4`, `MKV`, `MP3`) protocol badges and keyword watch indicators |
| `--green-text` | `#1B7832` | `#4BE072` | Completed status, `NFO 已生成` badges, and owned watch indicators |
| `--amber-text` | `#9C5600` | `#FFB84D` | FFmpeg merging progress, warning notices, and low-confidence scrape tags |
| `--red-text` / `--red-solid` | `#C81020` / `#CC1F2C` | `#FF746B` / `#D42A22` | Failed segments, offline alerts, and destructive confirmations (`>= 5.0:1`) |
| `--teal` | `#07747E` | `#48D2EA` | Subtitle (`VTT`, `SRT`) protocol pills and auto-NFO tags |

---

## 3. Typography Rules

Zero external font CDNs are loaded; typography honors the user's browser/OS root font size (no fixed `html { font-size: 14px }`) and scales via `rem` + `clamp()`.

- **Interface Sans Stack:** `-apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", system-ui, sans-serif`
- **Telemetry & Code Mono Stack:** `"SF Mono", ui-monospace, Menlo, Consolas, monospace`
- **Tabular Numerals:** All real-time speeds, percentages, segment counters, file sizes, and ETA use `font-variant-numeric: tabular-nums`.
- **Wrapping & Zoom Safety:** `h1–h3` apply `text-wrap: balance`; paragraphs/lists apply `text-wrap: pretty`; URLs/code apply `overflow-wrap: anywhere`; text-bearing buttons/controls use `min-block-size` (never fixed `height`) so 200% zoom and increased text spacing never clip content.
- **Mobile Input Zoom Prevention:** Under `@media (pointer: coarse), (max-width: 833px)`, all `input`, `select`, and `textarea` enforce `font-size: max(1rem, 1em)` (`>= 16px`) to eliminate iOS Safari auto-zoom.

---

## 4. Component Stylings & Native Web APIs

### Native Overlays & Top-Layer UI
- **Dialogs & Inspector Drawer:** Native `<dialog>` opened with `showModal()`, `closedby="any"` (or `closedby="none"` for Auth Login) with a pointer-outside fallback for browsers without `closedBy`, and pure CSS scroll containment (`dialog:modal { overscroll-behavior: contain; }` + `dialog::backdrop { overflow: hidden; overscroll-behavior: contain; }`) instead of mutating root `html` overflow. Entry/exit animate with `@starting-style`, `overlay`, and `transition-behavior: allow-discrete` (with a `data-closing` exit fallback for Firefox/Safari).
- **Cover Lightbox:** Native `<dialog>` with `aria-labelledby`, Escape/backdrop dismissal, and automatic focus return.
- **Toast Notifications:** Top-layer `popover="manual"` region that remains visible above modals without blocking interaction, pauses dismissal on hover/focus, and announces via `ariaNotify()` with a persistent `aria-live="polite"` fallback.
- **Destructive Confirmations:** Set `autofocus` on the safe `取消` button.

### Buttons, Controls & Forms
- **Adaptive Target Sizes:** `--target-size` defaults to `2rem` on fine pointers and bumps to `2.75rem` (`44px`) under `@media (pointer: coarse)`.
- **Form Ergonomics:** Search bars are wrapped in `<search>` landmarks; URL/path/header/cookie inputs set `autocorrect="off" autocapitalize="none" spellcheck="false"`, numeric inputs set `inputmode="numeric"`, and primary inputs set `enterkeyhint`. Validation highlights use `:user-invalid`.

### Segmented Controls, Filter Strips & Progress
- **Active Indicators:** True tablists (`任务分类`, `设置分类`, `订阅源设置`) use `role="tablist"` / `role="tab"` / `aria-selected` with keyboard arrow navigation; filter strips use `<fieldset>` + `aria-pressed`. Every active button renders a non-color bottom bar (`::after`) so state survives `forced-colors: active`.
- **Scrollable Horizontal Strips (`.sd-tabs-scroll`):** Apply `scroll-snap-type: inline proximity` and edge fade masks driven by `@property --fade-start / --fade-end` + `animation-timeline: scroll(self inline)` (with `IntersectionObserver` fallback).
- **Native `<progress>`:** Download tasks, watch completeness, and scrape jobs render native `<progress class="sd-progress">` elements with semantic fill custom properties and reduced-motion-safe transitions.

### Performance & Motion Safety
- **Off-Screen Deferral:** Long task, RSS, scrape, and ScriptCat resource lists apply `content-visibility: auto; contain-intrinsic-size: auto none auto ...` to below-the-fold rows.
- **Reduced Motion:** Skeleton shimmers only animate under `@media (prefers-reduced-motion: no-preference)`; spinners slow down under `@media (prefers-reduced-motion: reduce)`; top-layer transitions shorten to a subtle fade.

---

## 5. Layout Principles & Responsive Adaptation

Component layouts adapt primarily via **CSS Container Queries** (`container: main / panel / card / rss-main / inline-size`), reserving media queries for shell layout, pointer coarseness, and user preferences.

### Desktop (`>= 1280px`)
- **Two-Pane Native App Shell:** Fixed left sidebar (`14.5rem`) with compact 2-state theme switcher (reverts to system when toggled back to OS preference) + fluid main workspace (`max-inline-size: 80rem`).
- **RSS / Watch Master-Detail:** 2-column split (`17.5rem` source list + fluid detail stream).
- **Task Detail Inspector:** Right-docked `32.5rem` native `<dialog>` drawer.
- **Telemetry Strip:** 4 equal columns (`repeat(4, minmax(0, 1fr))`).

### Tablet / Compact Desktop (`834px – 1279px`)
- Sidebar collapses smoothly into a `4.5rem` icon rail; telemetry strip adapts via `@container main` to `2 × 2`; cards and forms collapse cleanly based on container width.

### Mobile (`<= 833px`)
- **Compact Sticky Header with Safe-Area & Scroll-Hide:** Respects `env(safe-area-inset-top/left/right)`, displays brand + status dot + live speed pill + prominent `+ 新建` CTA, and slides out of view on downward scroll (`container-type: scroll-state` with passive scroll fallback) while remaining visible on focus.
- **Spacious 5-Tab Bottom Bar:** Translucent bottom navigation (`任务`, `订阅`, `追更`, `刮削`, `设置`) with `repeat(5, minmax(0, 1fr))`, non-color top active indicator, and full `safe-area-inset-bottom/left/right` padding; root `html` sets matching `scroll-padding-block` so focused elements are never obscured.
- **Content-First First Screen:** Telemetry metrics switch to a compact horizontal swipe-snap strip with scroll fade hints so download tasks appear immediately above the fold; batch checkboxes hide behind an explicit `多选 / 完成` toggle on Tasks, RSS, and Watch views to maximize title readability while keeping full mobile batch selection usable.
- **Bottom-Sheet Dialogs & ScriptCat Mobile Sheet:** Modals, drawers, and the ScriptCat v1.4.0 userscript panel convert into bottom-anchored sheets (`inline-size: 100%; max-inline-size: 100dvw`) with drag handles, safe-area footers, Escape dismissal, and swipe-down closing in ScriptCat.
