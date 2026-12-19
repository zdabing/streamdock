use crate::contract::{
    RssActionErrorItem, RssFeedItem, RssItemStatus, RssSource, ScrapeSourceType, TaskStatus,
    WatchActionResult, WatchAuditItem, WatchAuditResult, WatchAuditStatus, WatchAuthorCandidate,
    WatchIndexSyncResult, WatchKind, WatchMatchLogic, WatchMode, WatchSubscription,
    WatchSubscriptionInput,
};
use crate::error::{CoreError, CoreResult};
use crate::rss_filter::{RssFilterRule, RssFilterVerdict, compile_rss_filter, evaluate_rss_filter};
use crate::rss_parser::{decode_xml_entities, parse_pub_date};
use crate::rss_service::{EnqueueOutcome, RssSubscriptionService};
use crate::scraper::detail::{extract_actors_from_text, extract_path_id};
use crate::scraper::matcher::{
    IndexedCatalogItem, NormalizedMatchText, extract_studio_codes, load_rss_catalog,
    normalize_match_text, resolve_wordpress_api_url, score_pair, search_wordpress_posts_paged,
};
use crate::store::{EnvConfigDefaults, LocalMediaRecord, Store};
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

pub fn normalize_url_fingerprint(raw: &str) -> String {
    let decoded = decode_xml_entities(raw);
    let mut s = decoded.trim().to_lowercase();
    if let Some(rest) = s.strip_prefix("https://") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("http://") {
        s = rest.to_string();
    }
    if let Some(rest) = s.strip_prefix("www.") {
        s = rest.to_string();
    }
    s.trim_end_matches('/').to_string()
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

struct AuthorAgg {
    display: String,
    count: usize,
    source_ids: HashSet<String>,
    source_names: HashMap<String, String>,
    latest_pub_date: i64,
    sample_titles: Vec<String>,
}

fn push_author_candidate(
    map: &mut HashMap<String, AuthorAgg>,
    display: &str,
    source_id: &str,
    source_name: &str,
    pub_date: i64,
    title: &str,
    count_override: Option<usize>,
) {
    let key = norm_text(display);
    if key.chars().count() < 2 {
        return;
    }
    let entry = map.entry(key).or_insert_with(|| AuthorAgg {
        display: display.trim().to_string(),
        count: 0,
        source_ids: HashSet::new(),
        source_names: HashMap::new(),
        latest_pub_date: 0,
        sample_titles: Vec::new(),
    });
    if let Some(ov) = count_override {
        entry.count = entry.count.max(ov);
    } else {
        entry.count += 1;
    }
    entry.source_ids.insert(source_id.to_string());
    entry
        .source_names
        .insert(source_id.to_string(), source_name.to_string());
    if pub_date > entry.latest_pub_date {
        entry.latest_pub_date = pub_date;
    }
    if entry.sample_titles.len() < 3
        && !title.is_empty()
        && !entry.sample_titles.contains(&title.to_string())
    {
        entry.sample_titles.push(title.to_string());
    }
}

async fn enrich_rss_items_from_origin_index(
    sources: &[RssSource],
    items: &mut [RssFeedItem],
    cancel: &CancellationToken,
) {
    if items.is_empty() || cancel.is_cancelled() {
        return;
    }
    let source_by_id: HashMap<&str, &RssSource> = sources
        .iter()
        .filter(|s| s.enabled && s.mode == crate::contract::RssSourceMode::Rss)
        .map(|s| (s.id.as_str(), s))
        .collect();
    if source_by_id.is_empty() {
        return;
    }

    let mut present_ids: Vec<&str> = Vec::new();
    let mut seen_ids = HashSet::new();
    for item in items.iter() {
        if source_by_id.contains_key(item.source_id.as_str())
            && seen_ids.insert(item.source_id.as_str())
        {
            present_ids.push(item.source_id.as_str());
        }
    }
    if present_ids.is_empty() {
        return;
    }

    let mut origin_maps: HashMap<String, HashMap<String, String>> = HashMap::new();
    for sid in present_ids {
        if cancel.is_cancelled() {
            break;
        }
        let Some(src) = source_by_id.get(sid) else {
            continue;
        };
        let map = crate::rss_parser::fetch_origin_author_map(
            &src.url,
            &src.referer,
            &src.cookies,
            &src.user_agent,
            cancel,
        )
        .await;
        if !map.is_empty() {
            origin_maps.insert(sid.to_string(), map);
        }
    }

    if origin_maps.is_empty() {
        return;
    }
    for item in items.iter_mut() {
        let Some(author_map) = origin_maps.get(&item.source_id) else {
            continue;
        };
        let mut pid = extract_path_id(&item.link).to_ascii_lowercase();
        if pid.is_empty() {
            pid = extract_path_id(&item.guid).to_ascii_lowercase();
        }
        if pid.is_empty() {
            continue;
        }
        if let Some(author) = author_map.get(&pid) {
            if !item.authors.iter().any(|a| a.eq_ignore_ascii_case(author)) {
                item.authors.insert(0, author.clone());
            }
        }
    }
}

pub async fn search_authors_async(
    store: &Store,
    sources: &[RssSource],
    query: &str,
    limit: usize,
    cancel: CancellationToken,
) -> CoreResult<Vec<WatchAuthorCandidate>> {
    let q_trimmed = query.trim();
    let q = norm_text(q_trimmed);
    let source_names: HashMap<String, String> = sources
        .iter()
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();

    let (mut rss_items, scrape_cfg) = {
        let items = store.load_all_rss_items(&[])?;
        let server_cfg = store.load_server_config(&EnvConfigDefaults::default()).ok();
        let fallback_dir = server_cfg
            .as_ref()
            .map(|c| c.save_dir.as_str())
            .unwrap_or("./downloads");
        let sc = store.load_scrape_config(fallback_dir).ok();
        (items, sc)
    };
    enrich_rss_items_from_origin_index(sources, &mut rss_items, &cancel).await;

    let mut map: HashMap<String, AuthorAgg> = HashMap::new();

    // 1. SQLite RSS cached items (authors, tags, and title match fallback)
    for item in &rss_items {
        let sname = source_names
            .get(&item.source_id)
            .cloned()
            .unwrap_or_else(|| item.source_id.clone());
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

        let mut hit_q_via_named = false;
        for name in names {
            let key = norm_text(&name);
            if !q.is_empty() && !key.contains(&q) {
                continue;
            }
            if !q.is_empty() {
                hit_q_via_named = true;
            }
            push_author_candidate(
                &mut map,
                &name,
                &item.source_id,
                &sname,
                item.pub_date,
                &item.title,
                None,
            );
        }

        if !q.is_empty() && !hit_q_via_named && norm_text(&item.title).contains(&q) {
            push_author_candidate(
                &mut map,
                q_trimmed,
                &item.source_id,
                &sname,
                item.pub_date,
                &item.title,
                None,
            );
        }
    }

    // 2. Scrape data sources (RSS catalogs + WordPress REST API)
    if let Some(sc) = scrape_cfg {
        let covered_rss_urls: HashSet<String> = sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| normalize_url_fingerprint(&s.url))
            .collect();

        for src in sc.sources {
            if cancel.is_cancelled() || !src.enabled || src.url.trim().is_empty() {
                continue;
            }
            let src_label = if src.name.trim().is_empty() {
                src.url.clone()
            } else {
                src.name.clone()
            };
            match src.source_type {
                ScrapeSourceType::Rss => {
                    if covered_rss_urls.contains(&normalize_url_fingerprint(&src.url)) {
                        continue;
                    }
                    if let Ok(catalog) =
                        load_rss_catalog(&src.url, Some(store.cache_dir()), false, &cancel).await
                    {
                        for it in &catalog.items {
                            let mut actors: Vec<String> = Vec::new();
                            let mut seen_a = HashSet::new();
                            for a in it
                                .authors
                                .iter()
                                .cloned()
                                .chain(extract_actors_from_text(&it.title))
                            {
                                let k = norm_text(&a);
                                if k.chars().count() >= 2 && seen_a.insert(k) {
                                    actors.push(a);
                                }
                            }
                            let mut hit_named = false;
                            for actor in actors {
                                if q.is_empty() || norm_text(&actor).contains(&q) {
                                    hit_named = true;
                                    push_author_candidate(
                                        &mut map,
                                        &actor,
                                        &src.id,
                                        &src_label,
                                        parse_pub_date(&it.pub_date),
                                        &it.title,
                                        None,
                                    );
                                }
                            }
                            if !q.is_empty() && !hit_named {
                                for tag in &it.tags {
                                    if norm_text(tag).contains(&q) {
                                        hit_named = true;
                                        push_author_candidate(
                                            &mut map,
                                            tag,
                                            &src.id,
                                            &src_label,
                                            parse_pub_date(&it.pub_date),
                                            &it.title,
                                            None,
                                        );
                                    }
                                }
                            }
                            if !q.is_empty() && !hit_named && norm_text(&it.title).contains(&q) {
                                push_author_candidate(
                                    &mut map,
                                    q_trimmed,
                                    &src.id,
                                    &src_label,
                                    parse_pub_date(&it.pub_date),
                                    &it.title,
                                    None,
                                );
                            }
                        }
                    }
                }
                ScrapeSourceType::Wordpress => {
                    if q.is_empty() {
                        continue;
                    }
                    if let Ok(api_url) = resolve_wordpress_api_url(&src.url) {
                        if let Ok((posts, wp_total)) = search_wordpress_posts_paged(
                            &api_url,
                            q_trimmed,
                            src.referer.as_deref(),
                            50,
                            1,
                            &cancel,
                        )
                        .await
                        {
                            let mut any_named_hit = false;
                            for p in &posts {
                                let pub_ts = parse_pub_date(&p.pub_date);
                                for actor in &p.actors {
                                    if norm_text(actor).contains(&q) {
                                        any_named_hit = true;
                                        push_author_candidate(
                                            &mut map, actor, &src.id, &src_label, pub_ts, &p.title,
                                            None,
                                        );
                                    }
                                }
                                for tag in &p.tags {
                                    if norm_text(tag).contains(&q) {
                                        any_named_hit = true;
                                        push_author_candidate(
                                            &mut map, tag, &src.id, &src_label, pub_ts, &p.title,
                                            None,
                                        );
                                    }
                                }
                            }
                            if !posts.is_empty() && !any_named_hit {
                                let total_hint = wp_total.unwrap_or(posts.len());
                                for p in &posts {
                                    push_author_candidate(
                                        &mut map,
                                        q_trimmed,
                                        &src.id,
                                        &src_label,
                                        parse_pub_date(&p.pub_date),
                                        &p.title,
                                        Some(total_hint),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Read local Emby NFO actors from SQLite local_media_index (zero-scan after init)
    {
        let q_clone = q.clone();
        let store_c = store.clone();
        let sources_c = sources.to_vec();
        let (local_entries, _) = tokio::task::spawn_blocking(move || {
            load_or_init_local_entries(&store_c, &sources_c, &[])
        })
        .await
        .unwrap_or_default();
        for lf in local_entries {
            for actor in lf.nfo_actors {
                if q_clone.is_empty() || norm_text(&actor).contains(&q_clone) {
                    push_author_candidate(
                        &mut map,
                        &actor,
                        "local-library",
                        "本地媒体库",
                        0,
                        &lf.title_hint,
                        None,
                    );
                }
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
                .map(|id| {
                    agg.source_names
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.clone())
                })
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

#[derive(Debug, Default)]
struct NfoFingerprint {
    titles: Vec<String>,
    ids: Vec<String>,
    actors: Vec<String>,
}

#[derive(Debug)]
struct LocalVideoEntry {
    path: String,
    title_hint: String,
    norm_filename: NormalizedMatchText,
    norm_parent_folder: Option<NormalizedMatchText>,
    nfo_title_norms: Vec<NormalizedMatchText>,
    nfo_ids: Vec<String>,
    nfo_actors: Vec<String>,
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

fn collect_local_scan_dirs(
    store: &Store,
    sources: &[RssSource],
    custom_dirs: &[String],
) -> Vec<String> {
    let mut raw_list: Vec<String> = Vec::new();
    if !custom_dirs.is_empty() {
        raw_list.extend(custom_dirs.iter().cloned());
    } else {
        let server_cfg = store.load_server_config(&EnvConfigDefaults::default()).ok();
        let fallback_dir = server_cfg
            .as_ref()
            .map(|c| c.save_dir.as_str())
            .unwrap_or("./downloads");
        if let Ok(sc) = store.load_scrape_config(fallback_dir) {
            if !sc.output_dir.trim().is_empty() {
                raw_list.push(sc.output_dir);
            }
            raw_list.extend(sc.scan_dirs);
        }
        if let Some(cfg) = server_cfg {
            if !cfg.save_dir.trim().is_empty() {
                raw_list.push(cfg.save_dir);
            }
        }
        for s in sources {
            if !s.scrape_output_dir.trim().is_empty() {
                raw_list.push(s.scrape_output_dir.clone());
            }
            if !s.save_dir.trim().is_empty() {
                raw_list.push(s.save_dir.clone());
            }
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_list {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let abs = crate::format_options::absolutize(Path::new(trimmed));
        if !abs.is_dir() {
            continue;
        }
        let s = abs.to_string_lossy().to_string();
        let key = if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s.clone()
        };
        if seen.insert(key) {
            out.push(s);
        }
    }
    out
}

fn parse_nfo_fingerprints(nfo_path: &Path) -> NfoFingerprint {
    static TITLE_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:title|originaltitle)>([\s\S]*?)</(?:title|originaltitle)>").unwrap()
    });
    static ID_RX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:uniqueid|website|source|num)\b[^>]*>([\s\S]*?)</(?:uniqueid|website|source|num)>")
            .unwrap()
    });
    static ACTOR_RX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<actor>\s*<name>([\s\S]*?)</name>").unwrap());

    let Ok(content) = std::fs::read_to_string(nfo_path) else {
        return NfoFingerprint::default();
    };

    let mut fp = NfoFingerprint::default();
    let mut seen_titles = HashSet::new();
    for cap in TITLE_RX.captures_iter(&content) {
        let val = decode_xml_entities(&cap[1]).trim().to_string();
        if !val.is_empty() && seen_titles.insert(val.to_lowercase()) {
            fp.titles.push(val);
        }
    }

    let mut seen_ids = HashSet::new();
    let mut push_id = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen_ids.insert(trimmed.to_string()) {
            fp.ids.push(trimmed.to_string());
        }
    };
    for cap in ID_RX.captures_iter(&content) {
        let decoded = decode_xml_entities(&cap[1]).trim().to_string();
        if decoded.is_empty() {
            continue;
        }
        push_id(&decoded.to_lowercase());
        let url_fp = normalize_url_fingerprint(&decoded);
        push_id(&url_fp);
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            let pid = extract_path_id(&decoded).to_lowercase();
            if pid.chars().count() >= 3 {
                push_id(&pid);
            }
        }
    }

    let mut seen_actors = HashSet::new();
    for cap in ACTOR_RX.captures_iter(&content) {
        let actor = decode_xml_entities(&cap[1]).trim().to_string();
        if !actor.is_empty() && seen_actors.insert(norm_text(&actor)) {
            fp.actors.push(actor);
        }
    }

    fp
}

fn path_key(raw: &str) -> String {
    if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw.to_string()
    }
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn combined_nfo_mtime_ms(video_path: &Path) -> i64 {
    let sidecar = video_path.with_extension("nfo");
    let movie = video_path.parent().map(|p| p.join("movie.nfo"));
    let m1 = if sidecar.is_file() {
        file_mtime_ms(&sidecar)
    } else {
        0
    };
    let m2 = movie
        .as_ref()
        .filter(|p| p.is_file())
        .map(|p| file_mtime_ms(p))
        .unwrap_or(0);
    m1.max(m2)
}

fn build_local_media_record(
    path: &Path,
    root_dir: &str,
    root_keys: &HashSet<String>,
    now: i64,
) -> Option<LocalMediaRecord> {
    if !path.is_file() || !is_video_ext(path) {
        return None;
    }
    let abs_path = crate::format_options::absolutize(path);
    let full = abs_path.to_string_lossy().to_string();
    let name = abs_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = abs_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or(name);

    let parent_folder = abs_path
        .parent()
        .and_then(|parent| {
            let ps = parent.to_string_lossy().to_string();
            if root_keys.contains(&path_key(&ps)) {
                None
            } else {
                parent.file_name().map(|n| n.to_string_lossy().to_string())
            }
        })
        .unwrap_or_default();

    let mut nfo_titles: Vec<String> = Vec::new();
    let mut nfo_ids: Vec<String> = Vec::new();
    let mut nfo_actors: Vec<String> = Vec::new();
    let sidecar_nfo = abs_path.with_extension("nfo");
    let movie_nfo = abs_path.parent().map(|p| p.join("movie.nfo"));
    for candidate_nfo in [Some(sidecar_nfo), movie_nfo].into_iter().flatten() {
        if candidate_nfo.is_file() {
            let fp = parse_nfo_fingerprints(&candidate_nfo);
            nfo_titles.extend(fp.titles);
            nfo_ids.extend(fp.ids);
            nfo_actors.extend(fp.actors);
        }
    }

    let mut code_set = HashSet::new();
    let mut codes = Vec::new();
    for c in extract_studio_codes(&stem) {
        if code_set.insert(c.code.clone()) {
            codes.push(c.code);
        }
    }
    if !parent_folder.is_empty() {
        for c in extract_studio_codes(&parent_folder) {
            if code_set.insert(c.code.clone()) {
                codes.push(c.code);
            }
        }
    }
    for t in &nfo_titles {
        for c in extract_studio_codes(t) {
            if code_set.insert(c.code.clone()) {
                codes.push(c.code);
            }
        }
    }

    Some(LocalMediaRecord {
        path: full,
        root_dir: root_dir.to_string(),
        stem,
        parent_folder,
        file_mtime: file_mtime_ms(&abs_path),
        nfo_mtime: combined_nfo_mtime_ms(&abs_path),
        nfo_titles,
        nfo_ids,
        nfo_actors,
        codes,
        indexed_at: now,
    })
}

fn record_to_entry(rec: LocalMediaRecord) -> LocalVideoEntry {
    let title_hint = rec
        .nfo_titles
        .first()
        .cloned()
        .unwrap_or_else(|| rec.stem.clone());
    let nfo_title_norms = rec
        .nfo_titles
        .iter()
        .map(|t| normalize_match_text(t))
        .collect();
    let norm_parent_folder =
        (!rec.parent_folder.is_empty()).then(|| normalize_match_text(&rec.parent_folder));
    LocalVideoEntry {
        path: rec.path,
        title_hint,
        norm_filename: normalize_match_text(&rec.stem),
        norm_parent_folder,
        nfo_title_norms,
        nfo_ids: rec.nfo_ids,
        nfo_actors: rec.nfo_actors,
        codes: rec.codes,
    }
}

pub fn index_single_local_video(store: &Store, video_path: &str) -> CoreResult<bool> {
    let trimmed = video_path.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let abs = crate::format_options::absolutize(Path::new(trimmed));
    let root_dir = abs
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let root_keys = HashSet::new();
    let Some(rec) = build_local_media_record(&abs, &root_dir, &root_keys, now_ms()) else {
        return Ok(false);
    };
    store.upsert_local_media(&rec)?;
    Ok(true)
}

pub fn remove_local_media_path(store: &Store, video_path: &str) {
    let trimmed = video_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = store.delete_local_media_path(trimmed);
    let abs = crate::format_options::absolutize(Path::new(trimmed));
    let abs_str = abs.to_string_lossy().to_string();
    if abs_str != trimmed {
        let _ = store.delete_local_media_path(&abs_str);
    }
}

pub fn sync_local_media_index(
    store: &Store,
    sources: &[RssSource],
    custom_dirs: &[String],
) -> CoreResult<WatchIndexSyncResult> {
    let dirs = collect_local_scan_dirs(store, sources, custom_dirs);
    let existing = store.list_local_media()?;
    let mut existing_by_key: HashMap<String, LocalMediaRecord> = existing
        .into_iter()
        .map(|r| (path_key(&r.path), r))
        .collect();

    let root_keys: HashSet<String> = dirs.iter().map(|d| path_key(d)).collect();
    let now = now_ms();

    let mut seen_keys = HashSet::new();
    let mut to_upsert: Vec<LocalMediaRecord> = Vec::new();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut unchanged = 0usize;
    let mut total_scanned = 0usize;

    for root_dir in &dirs {
        let mut stack = vec![PathBuf::from(root_dir)];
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
                let abs_path = crate::format_options::absolutize(&path);
                let full = abs_path.to_string_lossy().to_string();
                let key = path_key(&full);
                if !seen_keys.insert(key.clone()) {
                    continue;
                }
                total_scanned += 1;

                let cur_file_mtime = file_mtime_ms(&abs_path);
                let cur_nfo_mtime = combined_nfo_mtime_ms(&abs_path);
                if let Some(prev) = existing_by_key.remove(&key) {
                    if prev.file_mtime == cur_file_mtime
                        && prev.nfo_mtime == cur_nfo_mtime
                        && prev.root_dir == *root_dir
                    {
                        unchanged += 1;
                        continue;
                    }
                    if let Some(rec) =
                        build_local_media_record(&abs_path, root_dir, &root_keys, now)
                    {
                        to_upsert.push(rec);
                        updated += 1;
                    }
                } else if let Some(rec) =
                    build_local_media_record(&abs_path, root_dir, &root_keys, now)
                {
                    to_upsert.push(rec);
                    added += 1;
                }

                if total_scanned >= 30_000 {
                    break;
                }
            }
            if total_scanned >= 30_000 {
                break;
            }
        }
    }

    // Delete stale entries under scanned roots (or all missing entries on full sync)
    let mut to_delete = Vec::new();
    for leftover in existing_by_key.into_values() {
        let in_scanned_root = root_keys.contains(&path_key(&leftover.root_dir))
            || dirs
                .iter()
                .any(|d| path_key(&leftover.path).starts_with(&path_key(d)));
        if custom_dirs.is_empty() || in_scanned_root {
            if !Path::new(&leftover.path).is_file() || in_scanned_root {
                to_delete.push(leftover.path);
            }
        }
    }
    let removed = to_delete.len();

    store.upsert_local_media_batch(&to_upsert)?;
    store.delete_local_media_paths(&to_delete)?;

    let total_videos = store.count_local_media()?;
    Ok(WatchIndexSyncResult {
        scanned_dirs: dirs,
        total_videos,
        added,
        updated,
        removed,
        unchanged,
        synced_at: now,
    })
}

fn load_or_init_local_entries(
    store: &Store,
    sources: &[RssSource],
    custom_dirs: &[String],
) -> (Vec<LocalVideoEntry>, Vec<String>) {
    let dirs = collect_local_scan_dirs(store, sources, custom_dirs);
    let mut records = store.list_local_media().unwrap_or_default();

    if custom_dirs.is_empty() {
        if records.is_empty() && !dirs.is_empty() {
            let _ = sync_local_media_index(store, sources, &[]);
            records = store.list_local_media().unwrap_or_default();
        }
        let entries = records.into_iter().map(record_to_entry).collect();
        return (entries, dirs);
    }

    let dir_keys: Vec<String> = dirs.iter().map(|d| path_key(d)).collect();
    let matches_custom = |r: &LocalMediaRecord| {
        let pk = path_key(&r.path);
        dir_keys.iter().any(|dk| pk.starts_with(dk))
    };
    let mut filtered: Vec<LocalMediaRecord> = records.into_iter().filter(matches_custom).collect();
    if filtered.is_empty() && !dirs.is_empty() {
        let _ = sync_local_media_index(store, sources, custom_dirs);
        filtered = store
            .list_local_media()
            .unwrap_or_default()
            .into_iter()
            .filter(matches_custom)
            .collect();
    }
    let entries = filtered.into_iter().map(record_to_entry).collect();
    (entries, dirs)
}

pub async fn audit_subscription_async(
    store: &Store,
    sources: &[RssSource],
    subscription_id: &str,
    cancel: CancellationToken,
) -> CoreResult<WatchAuditResult> {
    let mut sub = store
        .get_watch_subscription(subscription_id.trim())?
        .ok_or_else(|| CoreError::msg("追更订阅不存在"))?;

    let mut source_names: HashMap<String, String> = sources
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

    let (rss_items, overrides, tasks, scrape_cfg) = {
        let items = store.load_all_rss_items(&effective_source_ids)?;
        let ov = store.list_watch_overrides(&sub.id)?;
        let t_map: HashMap<String, crate::contract::TaskItem> = store
            .load_tasks_ordered()
            .unwrap_or_default()
            .into_iter()
            .map(|t| (t.url.clone(), t))
            .collect();
        let server_cfg = store.load_server_config(&EnvConfigDefaults::default()).ok();
        let fallback_dir = server_cfg
            .as_ref()
            .map(|c| c.save_dir.as_str())
            .unwrap_or("./downloads");
        let sc = store.load_scrape_config(fallback_dir).ok();
        (items, ov, t_map, sc)
    };

    let mut upstream_sources: Vec<String> = Vec::new();
    let mut seen_source_labels = HashSet::new();
    let mut push_upstream_label = |label: &str| {
        let clean = label.trim();
        if !clean.is_empty() && seen_source_labels.insert(clean.to_string()) {
            upstream_sources.push(clean.to_string());
        }
    };
    for sid in &effective_source_ids {
        if let Some(n) = source_names.get(sid) {
            push_upstream_label(n);
        }
    }

    let mut all_items = rss_items;
    enrich_rss_items_from_origin_index(sources, &mut all_items, &cancel).await;
    let covered_rss_urls: HashSet<String> = sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| normalize_url_fingerprint(&s.url))
        .collect();

    // Also pull from enabled scrape data sources (RSS catalogs + WordPress search)
    if let Some(sc) = scrape_cfg {
        for src in sc.sources {
            if cancel.is_cancelled() || !src.enabled || src.url.trim().is_empty() {
                continue;
            }
            if !sub.source_ids.is_empty() && !sub.source_ids.iter().any(|id| id == &src.id) {
                continue;
            }
            let src_label = if src.name.trim().is_empty() {
                src.url.clone()
            } else {
                src.name.clone()
            };
            source_names
                .entry(src.id.clone())
                .or_insert_with(|| src_label.clone());

            match src.source_type {
                ScrapeSourceType::Rss => {
                    if covered_rss_urls.contains(&normalize_url_fingerprint(&src.url)) {
                        continue;
                    }
                    if let Ok(catalog) =
                        load_rss_catalog(&src.url, Some(store.cache_dir()), false, &cancel).await
                    {
                        push_upstream_label(&src_label);
                        for raw in &catalog.items {
                            let mut authors: Vec<String> = Vec::new();
                            let mut seen_a = HashSet::new();
                            for a in raw
                                .authors
                                .iter()
                                .cloned()
                                .chain(extract_actors_from_text(&raw.title))
                            {
                                let k = norm_text(&a);
                                if !k.is_empty() && seen_a.insert(k) {
                                    authors.push(a);
                                }
                            }
                            all_items.push(RssFeedItem {
                                source_id: src.id.clone(),
                                guid: raw.guid.clone(),
                                title: raw.title.clone(),
                                link: raw.page_url.clone(),
                                enclosure_url: String::new(),
                                enclosure_length: 0,
                                pub_date: parse_pub_date(&raw.pub_date),
                                pub_date_text: raw.pub_date.clone(),
                                tags: raw.tags.clone(),
                                authors,
                                cover_url: raw.cover_url.clone(),
                                fetched_at: 0,
                                status: RssItemStatus::New,
                                task_url: String::new(),
                                episode_key: String::new(),
                                reason: Default::default(),
                            });
                        }
                    }
                }
                ScrapeSourceType::Wordpress => {
                    if let Ok(api_url) = resolve_wordpress_api_url(&src.url) {
                        let mut wp_queried_ok = false;
                        for term in sub.terms.iter().take(5) {
                            if cancel.is_cancelled() {
                                break;
                            }
                            if let Ok((posts, _)) = search_wordpress_posts_paged(
                                &api_url,
                                term,
                                src.referer.as_deref(),
                                100,
                                5,
                                &cancel,
                            )
                            .await
                            {
                                wp_queried_ok = true;
                                for post in posts {
                                    all_items.push(RssFeedItem {
                                        source_id: src.id.clone(),
                                        guid: post.guid,
                                        title: post.title,
                                        link: post.page_url,
                                        enclosure_url: String::new(),
                                        enclosure_length: 0,
                                        pub_date: parse_pub_date(&post.pub_date),
                                        pub_date_text: post.pub_date,
                                        tags: post.tags,
                                        authors: post.actors,
                                        cover_url: post.cover_url,
                                        fetched_at: 0,
                                        status: RssItemStatus::New,
                                        task_url: String::new(),
                                        episode_key: String::new(),
                                        reason: Default::default(),
                                    });
                                }
                            }
                        }
                        if wp_queried_ok {
                            push_upstream_label(&src_label);
                        }
                    }
                }
            }
        }
    }

    let (local_files, scan_dirs) = {
        let store_c = store.clone();
        let sources_c = sources.to_vec();
        let custom_c = sub.scan_dirs.clone();
        tokio::task::spawn_blocking(move || {
            load_or_init_local_entries(&store_c, &sources_c, &custom_c)
        })
        .await
        .unwrap_or_default()
    };
    let local_video_count = local_files.len();

    // Build quick lookup maps for NFO fingerprints & studio codes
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
        let link_fp = normalize_url_fingerprint(&item.link);
        let guid_fp = normalize_url_fingerprint(&item.guid);
        let dedup_key = if !link_fp.is_empty() {
            link_fp.clone()
        } else {
            guid_fp.clone()
        };
        if !seen_guids.insert(dedup_key) {
            continue;
        }

        let guid_lower = item.guid.to_lowercase();
        let path_id = extract_path_id(&item.link).to_lowercase();

        // Check linked task in tasks map
        let linked_task = if !item.task_url.is_empty() {
            tasks.get(&item.task_url)
        } else {
            None
        }
        .or_else(|| {
            tasks.values().find(|t| {
                (!item.enclosure_url.is_empty() && t.url == item.enclosure_url)
                    || (!link_fp.is_empty()
                        && t.options
                            .as_ref()
                            .and_then(|o| o.source_url.as_deref())
                            .map(|u| normalize_url_fingerprint(u) == link_fp)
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
        } else if let Some(p) = (!link_fp.is_empty())
            .then(|| nfo_id_to_path.get(&link_fp))
            .flatten()
            .or_else(|| nfo_id_to_path.get(&guid_fp))
            .or_else(|| nfo_id_to_path.get(&guid_lower))
            .or_else(|| {
                (path_id.chars().count() >= 3)
                    .then(|| nfo_id_to_path.get(&path_id))
                    .flatten()
            })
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
                // L3 fuzzy title match against local video filenames, Emby movie folders & NFO titles
                let norm_item = normalize_match_text(&item.title);
                let indexed = IndexedCatalogItem {
                    guid: item.guid.clone(),
                    title: item.title.clone(),
                    page_url: item.link.clone(),
                    pub_date: item.pub_date_text.clone(),
                    tags: item.tags.clone(),
                    authors: item.authors.clone(),
                    cover_url: item.cover_url.clone(),
                    path_id: extract_path_id(&item.link),
                    compact: norm_item.compact,
                    no_bracket: norm_item.no_bracket,
                    bigrams: norm_item.bigrams,
                };
                let mut best_score = 0u32;
                let mut best_path: Option<String> = None;
                for lf in &local_files {
                    let mut s = score_pair(&lf.norm_filename, &indexed);
                    if let Some(ref pf) = lf.norm_parent_folder {
                        s = s.max(score_pair(pf, &indexed));
                    }
                    for nt in &lf.nfo_title_norms {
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
            cover_url: item.cover_url,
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
        scanned_dirs: scan_dirs,
        local_video_count,
        upstream_sources,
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

#[derive(Debug, Clone)]
pub struct WatchActionTarget {
    pub source_id: String,
    pub guid: String,
    pub link: String,
    pub title: String,
    pub enclosure_url: String,
    pub source_name: String,
}

pub async fn act_on_watch_items(
    rss_service: &RssSubscriptionService,
    store: &Store,
    subscription_id: &str,
    items: &[WatchActionTarget],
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

    for target in items {
        match action {
            "ignore" => {
                store.set_watch_override(&sub.id, &target.guid, "ignored", now)?;
                updated += 1;
            }
            "mark_owned" => {
                store.set_watch_override(&sub.id, &target.guid, "owned", now)?;
                updated += 1;
            }
            "unignore" => {
                store.delete_watch_override(&sub.id, &target.guid)?;
                updated += 1;
            }
            "download" => {
                let save_dir = (!sub.save_dir.is_empty()).then(|| sub.save_dir.clone());
                let res = match rss_service
                    .dispatch_watch_item(
                        &target.source_id,
                        &target.guid,
                        save_dir.clone(),
                        Some(sub.auto_scrape),
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(ok) => Ok(ok),
                    Err(err)
                        if !target.link.trim().is_empty()
                            || !target.enclosure_url.trim().is_empty() =>
                    {
                        let synthetic_item = RssFeedItem {
                            source_id: target.source_id.clone(),
                            guid: target.guid.clone(),
                            title: target.title.clone(),
                            link: target.link.clone(),
                            enclosure_url: target.enclosure_url.clone(),
                            ..Default::default()
                        };
                        let sname = if target.source_name.is_empty() {
                            sub.name.as_str()
                        } else {
                            target.source_name.as_str()
                        };
                        rss_service
                            .dispatch_direct_watch_item(
                                synthetic_item,
                                sname,
                                None,
                                save_dir,
                                Some(sub.auto_scrape),
                                cancel.clone(),
                            )
                            .await
                            .or(Err(err))
                    }
                    Err(err) => Err(err),
                };

                match res {
                    Ok(EnqueueOutcome::Queued) => {
                        let _ = store.delete_watch_override(&sub.id, &target.guid);
                        queued += 1;
                        updated += 1;
                    }
                    Ok(EnqueueOutcome::Skipped) => {
                        skipped += 1;
                    }
                    Err(err) => {
                        errors.push(RssActionErrorItem {
                            guid: target.guid.clone(),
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

    #[tokio::test]
    async fn audit_detects_emby_output_dir_and_movie_nfo() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let emby_dir = tmp.path().join("emby_library");
        let store = Store::open(&cache_dir, &EnvConfigDefaults::default()).unwrap();

        // Save scrape config pointing output_dir to emby_dir, with all external scrape sources disabled
        let mut sc = store.load_scrape_config("./downloads").unwrap();
        sc.output_dir = emby_dir.to_string_lossy().to_string();
        sc.scan_dirs = vec![tmp.path().join("empty_dl").to_string_lossy().to_string()];
        for s in &mut sc.sources {
            s.enabled = false;
        }
        store.save_scrape_config(&sc).unwrap();

        // Create RSS source and 3 items for author "nana"
        let rss_src = RssSource {
            id: "rss-1".into(),
            name: "测试站点".into(),
            mode: crate::contract::RssSourceMode::Rss,
            url: "https://example.com/rss.xml".into(),
            enabled: true,
            auto_download: false,
            interval_minutes: 60,
            max_per_fetch: 20,
            item_pattern: String::new(),
            include_pattern: String::new(),
            exclude_pattern: String::new(),
            use_regex: false,
            smart_episode: false,
            size_min_bytes: 0,
            size_max_bytes: 0,
            save_dir: String::new(),
            referer: String::new(),
            cookies: String::new(),
            user_agent: String::new(),
            auto_scrape: true,
            scrape_mode: crate::contract::ScrapeMode::Organize,
            scrape_output_dir: String::new(),
            scrape_transfer_mode: crate::contract::ScrapeTransferMode::Move,
            scrape_folder_template: crate::contract::ScrapeFolderTemplate::ActorTitle,
            scrape_poster_crop: crate::contract::ScrapePosterCrop::Center,
            scrape_download_images: true,
            last_fetch_at: 0,
            last_success_at: 0,
            last_error: String::new(),
            fail_count: 0,
            seeded: true,
            position: 1,
            total_count: 3,
            unread_count: 3,
        };
        store.save_rss_source(&rss_src).unwrap();

        let items = vec![
            RssFeedItem {
                source_id: "rss-1".into(),
                guid: "https://example.com/video/101?ref=rss".into(),
                title: "nana - 第一部作品".into(),
                link: "https://www.example.com/video/101/".into(),
                authors: vec!["nana".into()],
                status: RssItemStatus::New,
                ..Default::default()
            },
            RssFeedItem {
                source_id: "rss-1".into(),
                guid: "guid-202".into(),
                title: "nana - 第二部特别篇".into(),
                link: "https://example.com/video/202.html".into(),
                authors: vec!["nana".into()],
                status: RssItemStatus::New,
                ..Default::default()
            },
            RssFeedItem {
                source_id: "rss-1".into(),
                guid: "guid-303".into(),
                title: "nana - 第三部未下载".into(),
                link: "https://example.com/video/303".into(),
                authors: vec!["nana".into()],
                status: RssItemStatus::New,
                ..Default::default()
            },
        ];
        store.replace_rss_items("rss-1", &items).unwrap();

        // Video 1: Emby organized directory with movie.nfo (XML entity + www/trailing slash difference)
        let dir1 = emby_dir.join("nana").join("2025-05-01 第一部");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::write(dir1.join("renamed_file.mp4"), b"video").unwrap();
        std::fs::write(
            dir1.join("movie.nfo"),
            r#"<movie><title>第一部作品</title><website>https://example.com/video/101?a=1&amp;b=2</website><uniqueid type="rss">101</uniqueid><actor><name>nana</name></actor></movie>"#,
        )
        .unwrap();

        // Video 2: sidecar <stem>.nfo matching via <title>
        let dir2 = emby_dir.join("nana").join("2025-05-02 第二部");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir2.join("custom_name.mp4"), b"video").unwrap();
        std::fs::write(
            dir2.join("custom_name.nfo"),
            r#"<movie><title>nana - 第二部特别篇</title><actor><name>nana</name></actor></movie>"#,
        )
        .unwrap();

        let sub = create_subscription(
            &store,
            WatchSubscriptionInput {
                name: Some("nana".into()),
                kind: Some(WatchKind::Author),
                ..Default::default()
            },
        )
        .unwrap();

        let audit = audit_subscription_async(&store, &[rss_src], &sub.id, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(audit.local_video_count, 2);
        assert_eq!(audit.total, 3);
        assert_eq!(audit.owned, 2);
        assert_eq!(audit.missing, 1);
        assert_eq!(audit.completeness_pct, 67);
    }

    #[tokio::test]
    async fn search_authors_matches_rss_title_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("cache"), &EnvConfigDefaults::default()).unwrap();
        let mut sc = store.load_scrape_config("./downloads").unwrap();
        for s in &mut sc.sources {
            s.enabled = false;
        }
        store.save_scrape_config(&sc).unwrap();

        let rss_src = RssSource {
            id: "rss-1".into(),
            name: "测试源".into(),
            mode: crate::contract::RssSourceMode::Rss,
            url: "https://example.com/rss.xml".into(),
            enabled: true,
            auto_download: false,
            interval_minutes: 60,
            max_per_fetch: 20,
            item_pattern: String::new(),
            include_pattern: String::new(),
            exclude_pattern: String::new(),
            use_regex: false,
            smart_episode: false,
            size_min_bytes: 0,
            size_max_bytes: 0,
            save_dir: String::new(),
            referer: String::new(),
            cookies: String::new(),
            user_agent: String::new(),
            auto_scrape: true,
            scrape_mode: crate::contract::ScrapeMode::InPlace,
            scrape_output_dir: String::new(),
            scrape_transfer_mode: crate::contract::ScrapeTransferMode::Move,
            scrape_folder_template: crate::contract::ScrapeFolderTemplate::ActorTitle,
            scrape_poster_crop: crate::contract::ScrapePosterCrop::Center,
            scrape_download_images: true,
            last_fetch_at: 0,
            last_success_at: 0,
            last_error: String::new(),
            fail_count: 0,
            seeded: true,
            position: 1,
            total_count: 1,
            unread_count: 1,
        };
        store.save_rss_source(&rss_src).unwrap();
        store
            .replace_rss_items(
                "rss-1",
                &[RssFeedItem {
                    source_id: "rss-1".into(),
                    guid: "g-uu".into(),
                    title: "UU睡不着 最新合集 4K".into(),
                    link: "https://example.com/uu/1".into(),
                    authors: vec![],
                    tags: vec![],
                    status: RssItemStatus::New,
                    ..Default::default()
                }],
            )
            .unwrap();

        let hits =
            search_authors_async(&store, &[rss_src], "UU睡不着", 20, CancellationToken::new())
                .await
                .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "UU睡不着");
        assert_eq!(hits[0].count, 1);
    }

    #[test]
    fn local_index_incremental_sync_and_single_upsert() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let emby_dir = tmp.path().join("emby_library");
        let dl_dir = tmp.path().join("downloads");
        std::fs::create_dir_all(&emby_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();

        let store = Store::open(&cache_dir, &EnvConfigDefaults::default()).unwrap();
        let mut sc = store.load_scrape_config("./downloads").unwrap();
        sc.output_dir = emby_dir.to_string_lossy().to_string();
        sc.scan_dirs = vec![dl_dir.to_string_lossy().to_string()];
        for s in &mut sc.sources {
            s.enabled = false;
        }
        store.save_scrape_config(&sc).unwrap();

        let v1 = emby_dir
            .join("ActorA")
            .join("2025-01-01 Ep1")
            .join("v1.mp4");
        let v2 = emby_dir
            .join("ActorA")
            .join("2025-01-02 Ep2")
            .join("v2.mp4");
        std::fs::create_dir_all(v1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(v2.parent().unwrap()).unwrap();
        std::fs::write(&v1, b"1").unwrap();
        std::fs::write(&v2, b"2").unwrap();
        std::fs::write(
            v1.with_extension("nfo"),
            "<movie><title>Ep1</title></movie>",
        )
        .unwrap();

        // 1. First sync adds 2 videos
        let s1 = sync_local_media_index(&store, &[], &[]).unwrap();
        assert_eq!(s1.added, 2);
        assert_eq!(s1.total_videos, 2);

        // 2. Second sync with untouched files skips NFO parsing (unchanged == 2)
        let s2 = sync_local_media_index(&store, &[], &[]).unwrap();
        assert_eq!(s2.unchanged, 2);
        assert_eq!(s2.added, 0);
        assert_eq!(s2.updated, 0);
        assert_eq!(s2.removed, 0);

        // 3. Single O(1) upsert immediately makes newly downloaded video visible in SQLite
        let v3 = dl_dir.join("new_download.mp4");
        std::fs::write(&v3, b"3").unwrap();
        assert!(index_single_local_video(&store, &v3.to_string_lossy()).unwrap());
        assert_eq!(store.count_local_media().unwrap(), 3);

        // 4. Removing v2 on disk and syncing removes its stale row
        std::fs::remove_file(&v2).unwrap();
        let s3 = sync_local_media_index(&store, &[], &[]).unwrap();
        assert_eq!(s3.removed, 1);
        assert_eq!(s3.total_videos, 2);
    }
}
