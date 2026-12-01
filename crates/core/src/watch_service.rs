use crate::contract::{
    RssActionErrorItem, RssFeedItem, RssItemStatus, RssSource, TaskStatus, WatchActionResult,
    WatchAuditItem, WatchAuditResult, WatchAuditStatus, WatchAuthorCandidate, WatchKind,
    WatchMatchLogic, WatchMode, WatchSubscription, WatchSubscriptionInput,
};
use crate::error::{CoreError, CoreResult};
use crate::rss_filter::{RssFilterRule, RssFilterVerdict, compile_rss_filter, evaluate_rss_filter};
use crate::rss_service::{EnqueueOutcome, RssSubscriptionService};
use crate::scraper::matcher::{
    IndexedCatalogItem, extract_studio_codes, normalize_match_text, score_pair,
};
use crate::store::{EnvConfigDefaults, Store};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn norm_text(raw: &str) -> String {
    raw.nfkc().collect::<String>().trim().to_lowercase()
}

fn clean_terms(raw: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(['\n', '\r', ',', '，', '|']) {
            let trimmed = part.trim().trim_start_matches('@').trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = norm_text(trimmed);
            if !key.is_empty() && seen.insert(key) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

pub fn item_matches_watch(sub: &WatchSubscription, item: &RssFeedItem) -> bool {
    if sub.terms.is_empty() {
        return false;
    }

    let title_norm = norm_text(&item.title);
    let authors_norm: Vec<String> = item.authors.iter().map(|a| norm_text(a)).collect();
    let tags_norm: Vec<String> = item.tags.iter().map(|t| norm_text(t)).collect();
    let combined = format!(
        "{} {} {}",
        title_norm,
        authors_norm.join(" "),
        tags_norm.join(" ")
    );

    let term_matches = |term: &str| -> bool {
        let t = norm_text(term);
        if t.is_empty() {
            return false;
        }
        match sub.kind {
            WatchKind::Author => {
                authors_norm.iter().any(|a| a == &t || a.contains(&t))
                    || tags_norm.iter().any(|g| g == &t || g.contains(&t))
                    || title_norm.contains(&t)
            }
            WatchKind::Keyword => combined.contains(&t),
        }
    };

    let hit = match (sub.kind, sub.match_logic) {
        (WatchKind::Author, _) => sub.terms.iter().any(|t| term_matches(t)),
        (WatchKind::Keyword, WatchMatchLogic::Any) => sub.terms.iter().any(|t| term_matches(t)),
        (WatchKind::Keyword, WatchMatchLogic::All) => sub.terms.iter().all(|t| term_matches(t)),
    };

    if !hit {
        return false;
    }

    if !sub.include_pattern.trim().is_empty() || !sub.exclude_pattern.trim().is_empty() {
        let compiled = compile_rss_filter(&RssFilterRule {
            include_pattern: sub.include_pattern.clone(),
            exclude_pattern: sub.exclude_pattern.clone(),
            use_regex: false,
            smart_episode: false,
            size_min_bytes: 0,
            size_max_bytes: 0,
        });
        if matches!(
            evaluate_rss_filter(&compiled, &item.title, item.enclosure_length, None),
            RssFilterVerdict::Rejected { .. }
        ) {
            return false;
        }
    }

    true
}

pub fn search_authors(
    store: &Store,
    sources: &[RssSource],
    query: &str,
    limit: usize,
) -> CoreResult<Vec<WatchAuthorCandidate>> {
    let q = norm_text(query);
    let source_names: HashMap<String, String> = sources
        .iter()
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    let items = store.load_all_rss_items(&[])?;

    struct Agg {
        display: String,
        count: usize,
        source_ids: HashSet<String>,
        latest_pub_date: i64,
        sample_titles: Vec<String>,
    }

    let mut map: HashMap<String, Agg> = HashMap::new();
    for item in items {
        let mut names: Vec<String> = Vec::new();
        let mut local_seen = HashSet::new();
        for a in &item.authors {
            let k = norm_text(a);
            if k.chars().count() >= 2 && local_seen.insert(k) {
                names.push(a.clone());
            }
        }
        if names.is_empty() {
            for t in &item.tags {
                let k = norm_text(t);
                if k.chars().count() >= 2 && k.chars().count() <= 24 && local_seen.insert(k) {
                    names.push(t.clone());
                }
            }
        }

        for name in names {
            let key = norm_text(&name);
            if !q.is_empty() && !key.contains(&q) {
                continue;
            }
            let entry = map.entry(key).or_insert_with(|| Agg {
                display: name.clone(),
                count: 0,
                source_ids: HashSet::new(),
                latest_pub_date: 0,
                sample_titles: Vec::new(),
            });
            entry.count += 1;
            entry.source_ids.insert(item.source_id.clone());
            if item.pub_date > entry.latest_pub_date {
                entry.latest_pub_date = item.pub_date;
            }
            if entry.sample_titles.len() < 3 && !entry.sample_titles.contains(&item.title) {
                entry.sample_titles.push(item.title.clone());
            }
        }
    }

    let mut out: Vec<WatchAuthorCandidate> = map
        .into_values()
        .map(|agg| {
            let mut sids: Vec<String> = agg.source_ids.into_iter().collect();
            sids.sort();
            let snames = sids
                .iter()
                .map(|id| source_names.get(id).cloned().unwrap_or_else(|| id.clone()))
                .collect();
            WatchAuthorCandidate {
                name: agg.display,
                count: agg.count,
                source_ids: sids,
                source_names: snames,
                latest_pub_date: agg.latest_pub_date,
                sample_titles: agg.sample_titles,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.latest_pub_date.cmp(&a.latest_pub_date))
            .then_with(|| a.name.cmp(&b.name))
    });
    out.truncate(limit.clamp(1, 100));
    Ok(out)
}

pub fn create_subscription(
    store: &Store,
    input: WatchSubscriptionInput,
) -> CoreResult<WatchSubscription> {
    let kind = input.kind.unwrap_or(WatchKind::Author);
    let mut terms = clean_terms(input.terms.unwrap_or_default());
    let mut name = input.name.unwrap_or_default().trim().to_string();

    if name.is_empty() {
        name = match kind {
            WatchKind::Author => terms.first().cloned().unwrap_or_default(),
            WatchKind::Keyword => terms
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(" / "),
        };
    }
    if kind == WatchKind::Author && !name.is_empty() {
        let name_key = norm_text(&name);
        if !terms.iter().any(|t| norm_text(t) == name_key) {
            terms.insert(0, name.clone());
        }
    }
    if name.is_empty() || terms.is_empty() {
        return Err(CoreError::msg(match kind {
            WatchKind::Author => "请填写作者名称",
            WatchKind::Keyword => "请至少填写一个追更关键字",
        }));
    }

    let existing = store.list_watch_subscriptions()?;
    let next_pos = existing.iter().map(|s| s.position).max().unwrap_or(0) + 1;
    let now = now_ms();
    let mode = input.mode.unwrap_or(WatchMode::FollowNew);
    let auto_download = input.auto_download.unwrap_or(mode != WatchMode::Backfill);

    let sub = WatchSubscription {
        id: input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("watch-{}", uuid::Uuid::new_v4().simple())),
        name,
        kind,
        terms,
        match_logic: input.match_logic.unwrap_or(WatchMatchLogic::Any),
        mode,
        auto_download,
        source_ids: input
            .source_ids
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        scan_dirs: input
            .scan_dirs
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        min_match_score: input.min_match_score.unwrap_or(75).clamp(40, 100),
        include_pattern: input.include_pattern.unwrap_or_default().trim().to_string(),
        exclude_pattern: input.exclude_pattern.unwrap_or_default().trim().to_string(),
        save_dir: input.save_dir.unwrap_or_default().trim().to_string(),
        auto_scrape: input.auto_scrape.unwrap_or(true),
        enabled: input.enabled.unwrap_or(true),
        baseline_at: now,
        created_at: now,
        last_check_at: 0,
        position: next_pos,
        matched_count: 0,
        missing_count: 0,
    };

    store.save_watch_subscription(&sub)?;
    Ok(sub)
}

pub fn update_subscription(
    store: &Store,
    id: &str,
    input: WatchSubscriptionInput,
) -> CoreResult<WatchSubscription> {
    let mut sub = store
        .get_watch_subscription(id.trim())?
        .ok_or_else(|| CoreError::msg("追更订阅不存在"))?;

    if let Some(kind) = input.kind {
        sub.kind = kind;
    }
    if let Some(terms) = input.terms {
        sub.terms = clean_terms(terms);
    }
    if let Some(name) = input.name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            sub.name = trimmed.to_string();
        }
    }
    if sub.kind == WatchKind::Author && !sub.name.is_empty() {
        let key = norm_text(&sub.name);
        if !sub.terms.iter().any(|t| norm_text(t) == key) {
            sub.terms.insert(0, sub.name.clone());
        }
    }
    if sub.terms.is_empty() {
        return Err(CoreError::msg("至少需要保留一个作者名或关键字"));
    }
    if let Some(logic) = input.match_logic {
        sub.match_logic = logic;
    }
    if let Some(mode) = input.mode {
        sub.mode = mode;
    }
    if let Some(auto_dl) = input.auto_download {
        sub.auto_download = auto_dl;
    }
    if let Some(source_ids) = input.source_ids {
        sub.source_ids = source_ids
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(scan_dirs) = input.scan_dirs {
        sub.scan_dirs = scan_dirs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(score) = input.min_match_score {
        sub.min_match_score = score.clamp(40, 100);
    }
    if let Some(inc) = input.include_pattern {
        sub.include_pattern = inc.trim().to_string();
    }
    if let Some(exc) = input.exclude_pattern {
        sub.exclude_pattern = exc.trim().to_string();
    }
    if let Some(dir) = input.save_dir {
        sub.save_dir = dir.trim().to_string();
    }
    if let Some(auto_scrape) = input.auto_scrape {
        sub.auto_scrape = auto_scrape;
    }
    if let Some(enabled) = input.enabled {
        sub.enabled = enabled;
    }

    store.save_watch_subscription(&sub)?;
    Ok(sub)
}

#[derive(Debug)]
struct LocalVideoEntry {
    path: String,
    norm_filename: crate::scraper::matcher::NormalizedMatchText,
    nfo_title_norm: Option<crate::scraper::matcher::NormalizedMatchText>,
    nfo_ids: Vec<String>,
    codes: Vec<String>,
}

fn is_video_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mkv" | "mov" | "m4v" | "avi" | "flv" | "webm" | "wmv" | "ts")
    )
}

fn parse_nfo_fingerprints(nfo_path: &Path) -> (Option<String>, Vec<String>) {
    static TITLE_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<title>([\s\S]*?)</title>").unwrap());
    static ID_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?is)<(?:uniqueid|website|source)\b[^>]*>([\s\S]*?)</(?:uniqueid|website|source)>",
        )
        .unwrap()
    });
    let Ok(content) = std::fs::read_to_string(nfo_path) else {
        return (None, Vec::new());
    };
    let title = TITLE_RX
        .captures(&content)
        .map(|c| c[1].trim().to_string())
        .filter(|s| !s.is_empty());
    let mut ids = Vec::new();
    for cap in ID_RX.captures_iter(&content) {
        let val = cap[1].trim();
        if !val.is_empty() {
            ids.push(val.to_lowercase());
        }
    }
    (title, ids)
}

fn scan_local_inventory(dirs: &[String]) -> Vec<LocalVideoEntry> {
    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut stack: Vec<PathBuf> = dirs
        .iter()
        .map(|d| PathBuf::from(d.trim()))
        .filter(|p| p.exists())
        .collect();

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "@eaDir" || name == "#recycle" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !is_video_ext(&path) {
                continue;
            }
            let full = path.to_string_lossy().to_string();
            if !seen_paths.insert(full.clone()) {
                continue;
            }
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| name.clone());
            let nfo_path = path.with_extension("nfo");
            let (nfo_title, nfo_ids) = if nfo_path.exists() {
                parse_nfo_fingerprints(&nfo_path)
            } else {
                (None, Vec::new())
            };
            let codes: Vec<String> = extract_studio_codes(&stem)
                .into_iter()
                .map(|c| c.code)
                .collect();
            out.push(LocalVideoEntry {
                path: full,
                norm_filename: normalize_match_text(&stem),
                nfo_title_norm: nfo_title.as_deref().map(normalize_match_text),
                nfo_ids,
                codes,
            });
            if out.len() >= 20_000 {
                return out;
            }
        }
    }
    out
}

pub fn audit_subscription(
    store: &Store,
    sources: &[RssSource],
    subscription_id: &str,
) -> CoreResult<WatchAuditResult> {
    let mut sub = store
        .get_watch_subscription(subscription_id.trim())?
        .ok_or_else(|| CoreError::msg("追更订阅不存在"))?;

    let source_names: HashMap<String, String> = sources
        .iter()
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    let effective_source_ids: Vec<String> = if sub.source_ids.is_empty() {
        sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.clone())
            .collect()
    } else {
        sub.source_ids.clone()
    };

    let all_items = store.load_all_rss_items(&effective_source_ids)?;
    let overrides = store.list_watch_overrides(&sub.id)?;
    let tasks: HashMap<String, crate::contract::TaskItem> = store
        .load_tasks_ordered()
        .unwrap_or_default()
        .into_iter()
        .map(|t| (t.url.clone(), t))
        .collect();

    let scan_dirs: Vec<String> = if !sub.scan_dirs.is_empty() {
        sub.scan_dirs.clone()
    } else {
        let server_cfg = store.load_server_config(&EnvConfigDefaults::default()).ok();
        let fallback_dir = server_cfg
            .as_ref()
            .map(|c| c.save_dir.as_str())
            .unwrap_or("./downloads");
        let mut dirs = store
            .load_scrape_config(fallback_dir)
            .ok()
            .map(|c| c.scan_dirs)
            .unwrap_or_default();
        if let Some(cfg) = server_cfg {
            if !cfg.save_dir.trim().is_empty() && !dirs.iter().any(|d| d == &cfg.save_dir) {
                dirs.push(cfg.save_dir);
            }
        }
        dirs
    };
    let local_files = scan_local_inventory(&scan_dirs);

    // Build quick lookup maps for tasks and NFO fingerprints
    let mut nfo_id_to_path: HashMap<String, String> = HashMap::new();
    let mut code_to_path: HashMap<String, String> = HashMap::new();
    for lf in &local_files {
        for id in &lf.nfo_ids {
            nfo_id_to_path
                .entry(id.clone())
                .or_insert_with(|| lf.path.clone());
        }
        for code in &lf.codes {
            code_to_path
                .entry(code.clone())
                .or_insert_with(|| lf.path.clone());
        }
    }

    let mut seen_guids = HashSet::new();
    let mut audit_items = Vec::new();
    let mut owned = 0usize;
    let mut maybe_owned = 0usize;
    let mut downloading = 0usize;
    let mut missing = 0usize;
    let mut ignored = 0usize;

    for item in all_items {
        if !item_matches_watch(&sub, &item) {
            continue;
        }
        let dedup_key = if !item.link.is_empty() {
            item.link.to_lowercase()
        } else {
            item.guid.to_lowercase()
        };
        if !seen_guids.insert(dedup_key) {
            continue;
        }

        let guid_lower = item.guid.to_lowercase();
        let link_lower = item.link.to_lowercase();

        // Check linked task in tasks map
        let linked_task = if !item.task_url.is_empty() {
            tasks.get(&item.task_url)
        } else {
            None
        }
        .or_else(|| {
            tasks.values().find(|t| {
                (!item.enclosure_url.is_empty() && t.url == item.enclosure_url)
                    || (!item.link.is_empty()
                        && t.options
                            .as_ref()
                            .and_then(|o| o.source_url.as_deref())
                            .map(|u| u.eq_ignore_ascii_case(&item.link))
                            .unwrap_or(false))
            })
        });

        let (status, match_score, match_reason, local_path, task_url) = if let Some(ov) =
            overrides.get(&item.guid)
        {
            if ov == "ignored" {
                (
                    WatchAuditStatus::Ignored,
                    0,
                    Some("已手动忽略".to_string()),
                    None,
                    linked_task.map(|t| t.url.clone()),
                )
            } else {
                (
                    WatchAuditStatus::Owned,
                    100,
                    Some("已手动标记拥有".to_string()),
                    None,
                    linked_task.map(|t| t.url.clone()),
                )
            }
        } else if let Some(t) = linked_task {
            if t.status == TaskStatus::Done {
                (
                    WatchAuditStatus::Owned,
                    100,
                    Some("已下载完成".to_string()),
                    t.stats
                        .local_video
                        .clone()
                        .or_else(|| t.stats.filename.clone()),
                    Some(t.url.clone()),
                )
            } else {
                (
                    WatchAuditStatus::Downloading,
                    100,
                    Some("已在下载队列中".to_string()),
                    None,
                    Some(t.url.clone()),
                )
            }
        } else if let Some(p) = nfo_id_to_path
            .get(&guid_lower)
            .or_else(|| nfo_id_to_path.get(&link_lower))
        {
            (
                WatchAuditStatus::Owned,
                100,
                Some("NFO 指纹精确匹配".to_string()),
                Some(p.clone()),
                None,
            )
        } else {
            // L2 studio code match
            let item_codes = extract_studio_codes(&item.title);
            if let Some(found_path) = item_codes.iter().find_map(|c| code_to_path.get(&c.code)) {
                (
                    WatchAuditStatus::Owned,
                    95,
                    Some("编号精确匹配".to_string()),
                    Some(found_path.clone()),
                    None,
                )
            } else {
                // L3 fuzzy title match against local video filenames & NFO titles
                let norm_item = normalize_match_text(&item.title);
                let indexed = IndexedCatalogItem {
                    guid: item.guid.clone(),
                    title: item.title.clone(),
                    page_url: item.link.clone(),
                    pub_date: item.pub_date_text.clone(),
                    tags: item.tags.clone(),
                    path_id: String::new(),
                    compact: norm_item.compact,
                    no_bracket: norm_item.no_bracket,
                    bigrams: norm_item.bigrams,
                };
                let mut best_score = 0u32;
                let mut best_path: Option<String> = None;
                for lf in &local_files {
                    let mut s = score_pair(&lf.norm_filename, &indexed);
                    if let Some(ref nt) = lf.nfo_title_norm {
                        s = s.max(score_pair(nt, &indexed));
                    }
                    if s > best_score {
                        best_score = s;
                        best_path = Some(lf.path.clone());
                        if best_score >= 98 {
                            break;
                        }
                    }
                }
                if best_score >= sub.min_match_score {
                    (
                        WatchAuditStatus::Owned,
                        best_score,
                        Some(format!("本地标题匹配 {best_score}%")),
                        best_path,
                        None,
                    )
                } else if best_score >= 55 {
                    (
                        WatchAuditStatus::MaybeOwned,
                        best_score,
                        Some(format!("疑似已有 ({best_score}%)")),
                        best_path,
                        None,
                    )
                } else {
                    (WatchAuditStatus::Missing, best_score, None, None, None)
                }
            }
        };

        match status {
            WatchAuditStatus::Owned => owned += 1,
            WatchAuditStatus::MaybeOwned => maybe_owned += 1,
            WatchAuditStatus::Downloading => downloading += 1,
            WatchAuditStatus::Missing => missing += 1,
            WatchAuditStatus::Ignored => ignored += 1,
        }

        audit_items.push(WatchAuditItem {
            guid: item.guid,
            source_id: item.source_id.clone(),
            source_name: source_names
                .get(&item.source_id)
                .cloned()
                .unwrap_or_else(|| item.source_id.clone()),
            title: item.title,
            link: item.link,
            enclosure_url: item.enclosure_url,
            enclosure_length: item.enclosure_length,
            pub_date: item.pub_date,
            pub_date_text: item.pub_date_text,
            authors: item.authors,
            tags: item.tags,
            episode_key: item.episode_key,
            status,
            match_score,
            match_reason,
            local_path,
            task_url,
        });
    }

    let total = audit_items.len();
    let effective_total = total.saturating_sub(ignored);
    let completeness_pct = if effective_total == 0 {
        100
    } else {
        (((owned + downloading) as f64 / effective_total as f64) * 100.0).round() as u32
    };
    let audited_at = now_ms();

    sub.matched_count = total;
    sub.missing_count = missing;
    sub.last_check_at = audited_at;
    let _ = store.save_watch_subscription(&sub);

    Ok(WatchAuditResult {
        subscription_id: sub.id,
        total,
        owned,
        maybe_owned,
        downloading,
        missing,
        ignored,
        completeness_pct: completeness_pct.min(100),
        audited_at,
        items: audit_items,
    })
}

pub async fn dispatch_auto_follow_for_source(
    rss_service: &RssSubscriptionService,
    store: &Store,
    source: &RssSource,
    new_items: &[RssFeedItem],
    cancel: &CancellationToken,
) -> usize {
    if new_items.is_empty() {
        return 0;
    }
    let Ok(subs) = store.list_watch_subscriptions() else {
        return 0;
    };
    let active_subs: Vec<WatchSubscription> = subs
        .into_iter()
        .filter(|s| {
            s.enabled
                && s.auto_download
                && s.mode != WatchMode::Backfill
                && (s.source_ids.is_empty() || s.source_ids.iter().any(|id| id == &source.id))
        })
        .collect();

    if active_subs.is_empty() {
        return 0;
    }

    let mut queued = 0usize;
    let mut dispatched_guids = HashSet::new();
    for item in new_items {
        if cancel.is_cancelled() || item.status == RssItemStatus::Downloaded {
            continue;
        }
        if dispatched_guids.contains(&item.guid) {
            continue;
        }
        for sub in &active_subs {
            if sub.mode == WatchMode::FollowNew
                && item.pub_date > 0
                && sub.baseline_at > 0
                && item.pub_date < sub.baseline_at
            {
                continue;
            }
            if let Ok(ov) = store.list_watch_overrides(&sub.id) {
                if ov.get(&item.guid).map(String::as_str) == Some("ignored") {
                    continue;
                }
            }
            if !item_matches_watch(sub, item) {
                continue;
            }
            let save_dir = (!sub.save_dir.is_empty()).then(|| sub.save_dir.clone());
            match rss_service
                .dispatch_watch_item(
                    &source.id,
                    &item.guid,
                    save_dir,
                    Some(sub.auto_scrape),
                    cancel.clone(),
                )
                .await
            {
                Ok(EnqueueOutcome::Queued) => {
                    queued += 1;
                    dispatched_guids.insert(item.guid.clone());
                    break;
                }
                Ok(EnqueueOutcome::Skipped) => {
                    dispatched_guids.insert(item.guid.clone());
                    break;
                }
                Err(_) => {}
            }
        }
    }
    queued
}

pub async fn act_on_watch_items(
    rss_service: &RssSubscriptionService,
    store: &Store,
    subscription_id: &str,
    items: &[(String, String)], // (source_id, guid)
    action: &str,
    cancel: CancellationToken,
) -> CoreResult<WatchActionResult> {
    let sub = store
        .get_watch_subscription(subscription_id.trim())?
        .ok_or_else(|| CoreError::msg("追更订阅不存在"))?;

    let mut queued = 0usize;
    let mut skipped = 0usize;
    let mut updated = 0usize;
    let mut errors = Vec::new();
    let now = now_ms();

    for (source_id, guid) in items {
        match action {
            "ignore" => {
                store.set_watch_override(&sub.id, guid, "ignored", now)?;
                updated += 1;
            }
            "mark_owned" => {
                store.set_watch_override(&sub.id, guid, "owned", now)?;
                updated += 1;
            }
            "unignore" => {
                store.delete_watch_override(&sub.id, guid)?;
                updated += 1;
            }
            "download" => {
                let save_dir = (!sub.save_dir.is_empty()).then(|| sub.save_dir.clone());
                match rss_service
                    .dispatch_watch_item(
                        source_id,
                        guid,
                        save_dir,
                        Some(sub.auto_scrape),
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(EnqueueOutcome::Queued) => {
                        let _ = store.delete_watch_override(&sub.id, guid);
                        queued += 1;
                        updated += 1;
                    }
                    Ok(EnqueueOutcome::Skipped) => {
                        skipped += 1;
                    }
                    Err(err) => {
                        errors.push(RssActionErrorItem {
                            guid: guid.clone(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            _ => return Err(CoreError::msg("不支持的追更操作")),
        }
    }

    Ok(WatchActionResult {
        queued,
        skipped,
        updated,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(title: &str, authors: &[&str], tags: &[&str]) -> RssFeedItem {
        RssFeedItem {
            source_id: "src-1".into(),
            guid: format!("guid-{title}"),
            title: title.into(),
            link: format!("https://example.com/{title}"),
            authors: authors.iter().map(|s| s.to_string()).collect(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn matches_multi_author_and_aliases() {
        let sub = WatchSubscription {
            id: "w1".into(),
            name: "小樱".into(),
            kind: WatchKind::Author,
            terms: vec!["小樱".into(), "Sakura".into()],
            match_logic: WatchMatchLogic::Any,
            mode: WatchMode::FollowNew,
            auto_download: true,
            source_ids: vec![],
            scan_dirs: vec![],
            min_match_score: 75,
            include_pattern: String::new(),
            exclude_pattern: "预告".into(),
            save_dir: String::new(),
            auto_scrape: true,
            enabled: true,
            baseline_at: 0,
            created_at: 0,
            last_check_at: 0,
            position: 1,
            matched_count: 0,
            missing_count: 0,
        };

        assert!(item_matches_watch(
            &sub,
            &sample_item("春日游记", &["小樱", "合作者B"], &[])
        ));
        assert!(item_matches_watch(
            &sub,
            &sample_item("Sakura Vlog 4K", &[], &[])
        ));
        assert!(!item_matches_watch(
            &sub,
            &sample_item("Sakura 预告片", &["Sakura"], &[])
        ));
    }

    #[test]
    fn matches_multi_keyword_any_and_all() {
        let mut sub = WatchSubscription {
            id: "w2".into(),
            name: "4K纪录片".into(),
            kind: WatchKind::Keyword,
            terms: vec!["4K".into(), "纪录片".into()],
            match_logic: WatchMatchLogic::All,
            mode: WatchMode::FollowNew,
            auto_download: true,
            source_ids: vec![],
            scan_dirs: vec![],
            min_match_score: 75,
            include_pattern: String::new(),
            exclude_pattern: String::new(),
            save_dir: String::new(),
            auto_scrape: true,
            enabled: true,
            baseline_at: 0,
            created_at: 0,
            last_check_at: 0,
            position: 2,
            matched_count: 0,
            missing_count: 0,
        };

        assert!(item_matches_watch(
            &sub,
            &sample_item("地球脉动 4K 纪录片", &[], &[])
        ));
        assert!(!item_matches_watch(
            &sub,
            &sample_item("地球脉动 1080p 纪录片", &[], &[])
        ));

        sub.match_logic = WatchMatchLogic::Any;
        assert!(item_matches_watch(
            &sub,
            &sample_item("地球脉动 1080p 纪录片", &[], &[])
        ));
    }
}
