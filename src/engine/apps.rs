use super::usage::Ranking;
use crate::config::AppAliases;
use crate::model::{QueryIntent, UnifiedHit, UnifiedQuery};
use pinyin::ToPinyin;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

struct App {
    name: String,
    path: PathBuf,
    path_lower: String,
    canonical_target_lower: Option<String>,
    alias: Option<String>,
    exact_aliases: Vec<String>,
    keys: Vec<String>,
    terminal: bool,
}

struct CatalogSnapshot {
    apps: Vec<App>,
    path_commands: HashMap<String, PathBuf>,
}

fn is_terminal_stem(stem: &str) -> bool {
    matches!(
        stem,
        "pwsh"
            | "powershell"
            | "cmd"
            | "wt"
            | "wsl"
            | "git-bash"
            | "bash"
            | "wezterm"
            | "wezterm-gui"
            | "alacritty"
            | "nu"
            | "hyper"
            | "tabby"
            | "mintty"
            | "conemu"
            | "conemu64"
            | "cmder"
    )
}

fn is_generic_exe_stem(stem: &str) -> bool {
    matches!(
        stem,
        "update" | "launcher" | "setup" | "uninstall" | "unins000" | "elevate"
    )
}

fn path_stem_lower(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|s| !s.is_empty())
}

fn builtin_command_meta(
    name: &str,
    path_lower: &str,
    target: Option<&Path>,
) -> (&'static [&'static str], bool) {
    let target_stem = target.and_then(path_stem_lower);
    if let Some(spec) =
        crate::platform::apps::match_command_tool_spec(name, path_lower, target_stem.as_deref())
    {
        return (spec.aliases, spec.terminal);
    }
    (&[], target_stem.as_deref().is_some_and(is_terminal_stem))
}

pub(super) fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn keys_for(label: &str, keys: &mut Vec<String>) {
    keys.push(compact(label));
    let mut initials = String::new();
    let mut spelling = String::new();
    for word in label
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        keys.push(word.to_lowercase());
        let mut start = true;
        for c in word.chars() {
            if let Some(py) = c.to_pinyin() {
                spelling.push_str(py.plain());
                initials.extend(py.plain().chars().next());
                start = true;
            } else {
                spelling.extend(c.to_lowercase());
                if start {
                    initials.extend(c.to_lowercase());
                }
                start = false;
            }
        }
    }
    keys.push(spelling);
    if initials.len() >= 2 {
        keys.push(initials);
    }
}

// A single insertion, deletion, substitution or adjacent transposition.
// Caller supplies a compact ASCII query. Never slice a Unicode string by byte.
fn typo(q: &[u8], key: &[u8]) -> bool {
    if key.len() < 4 || q.len().abs_diff(key.len()) > 1 || !key.is_ascii() {
        return false;
    }
    let i = q.iter().zip(key).take_while(|(a, b)| a == b).count();
    if i == q.len().min(key.len()) {
        return true;
    }
    match q.len().cmp(&key.len()) {
        std::cmp::Ordering::Less => q[i..] == key[i + 1..],
        std::cmp::Ordering::Greater => q[i + 1..] == key[i..],
        std::cmp::Ordering::Equal => {
            q[i + 1..] == key[i + 1..]
                || (i + 1 < q.len()
                    && q[i] == key[i + 1]
                    && q[i + 1] == key[i]
                    && q[i + 2..] == key[i + 2..])
        }
    }
}

impl App {
    #[cfg(test)]
    fn new(name: String, path: PathBuf, aliases: &AppAliases) -> Self {
        let path_lower = path.to_string_lossy().to_ascii_lowercase();
        let (extra, terminal) = builtin_command_meta(&name, &path_lower, None);
        Self::new_with_meta(name, path, None, extra, terminal, aliases)
    }

    fn new_with_meta(
        name: String,
        path: PathBuf,
        target: Option<PathBuf>,
        extra_aliases: &[&str],
        terminal: bool,
        aliases: &AppAliases,
    ) -> Self {
        let path_lower = path.to_string_lossy().to_ascii_lowercase();
        let canonical_target_lower = match target.as_deref() {
            Some(t) => Some(t.to_string_lossy().to_ascii_lowercase()),
            None if path.is_absolute() => Some(path_lower.clone()),
            None => None,
        };
        let mut keys = Vec::new();
        keys_for(&name, &mut keys);
        let user_aliases = aliases.get(&name).map_or(&[][..], Vec::as_slice);
        for alias in user_aliases {
            keys_for(alias, &mut keys);
        }
        for alias in extra_aliases {
            keys_for(alias, &mut keys);
        }
        let alias = user_aliases
            .first()
            .cloned()
            .or_else(|| extra_aliases.first().map(|s| (*s).to_owned()));
        let mut exact_aliases: Vec<String> = user_aliases
            .iter()
            .map(|s| compact(s))
            .chain(extra_aliases.iter().map(|s| compact(s)))
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(stem) = target.as_deref().and_then(path_stem_lower) {
            if !is_generic_exe_stem(&stem) {
                let c = compact(&stem);
                if !c.is_empty() {
                    if !exact_aliases.contains(&c) {
                        exact_aliases.push(c.clone());
                    }
                    keys.push(c);
                }
            }
        }
        let mut unique = Vec::new();
        for key in keys {
            if !key.is_empty() && !unique.contains(&key) {
                unique.push(key);
            }
        }
        Self {
            name,
            path,
            path_lower,
            canonical_target_lower,
            alias,
            exact_aliases,
            keys: unique,
            terminal,
        }
    }

    fn hit(&self) -> UnifiedHit {
        UnifiedHit::App {
            name: self.name.clone(),
            path: self.path.clone(),
            alias: self.alias.clone(),
        }
    }

    fn canonical_target_lower(&self) -> Option<&str> {
        self.canonical_target_lower.as_deref()
    }

    fn score(&self, q: &str, partial: bool) -> Option<u32> {
        let name = self.keys.first()?;
        if name == q {
            return Some(600);
        }
        // A chosen alias takes precedence over inferred initials (e.g.
        // "ar" could also be generated from "App Recovery").
        if self.exact_aliases.iter().any(|key| key == q) {
            return Some(440);
        }
        if self.keys.iter().any(|key| key == q) {
            return Some(400);
        }
        if name.starts_with(q) {
            return Some(410);
        }
        if self.keys.iter().any(|key| key.starts_with(q)) {
            return Some(355);
        }
        if partial && self.keys.iter().any(|key| key.contains(q)) {
            return Some(200);
        }
        None
    }
}

#[derive(Default)]
pub struct Catalog {
    apps: Vec<App>,
    path_commands: HashMap<String, PathBuf>,
    favorites: HashSet<PathBuf>,
    pending: Option<Receiver<anyhow::Result<CatalogSnapshot>>>,
    refreshed: Option<Instant>,
    pub unavailable: bool,
}

fn record_app(app: &App, seen_targets: &mut HashSet<String>, seen_commands: &mut HashSet<String>) {
    if let Some(t) = app.canonical_target_lower() {
        seen_targets.insert(t.to_owned());
    }
    seen_targets.insert(app.path_lower.clone());
    for a in &app.exact_aliases {
        seen_commands.insert(a.clone());
    }
}

fn build_catalog_snapshot(
    installed: Vec<crate::platform::apps::InstalledApp>,
    portable: Vec<PathBuf>,
    curated: Vec<crate::platform::apps::DiscoveredTool>,
    path_commands: HashMap<String, PathBuf>,
    aliases: &AppAliases,
) -> CatalogSnapshot {
    let mut apps = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    let mut seen_commands: HashSet<String> = HashSet::new();

    for item in installed {
        let path_lower = item.path.to_string_lossy().to_ascii_lowercase();
        let (extra, terminal) =
            builtin_command_meta(&item.name, &path_lower, item.target.as_deref());
        let app = App::new_with_meta(item.name, item.path, item.target, extra, terminal, aliases);
        record_app(&app, &mut seen_targets, &mut seen_commands);
        apps.push(app);
    }

    for path in portable {
        let key = path.to_string_lossy().to_ascii_lowercase();
        if !seen_targets.contains(&key) {
            if let Some(name) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) {
                let (extra, terminal) = builtin_command_meta(&name, &key, Some(&path));
                let app =
                    App::new_with_meta(name, path.clone(), Some(path), extra, terminal, aliases);
                record_app(&app, &mut seen_targets, &mut seen_commands);
                apps.push(app);
            }
        }
    }

    for tool in curated {
        let path_key = tool.path.to_string_lossy().to_ascii_lowercase();
        let primary_key = compact(tool.primary_cmd);
        if seen_targets.contains(&path_key) || seen_commands.contains(&primary_key) {
            continue;
        }
        let app = App::new_with_meta(
            tool.name,
            tool.path.clone(),
            Some(tool.path),
            tool.aliases,
            tool.terminal,
            aliases,
        );
        record_app(&app, &mut seen_targets, &mut seen_commands);
        apps.push(app);
    }

    CatalogSnapshot {
        apps,
        path_commands,
    }
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn with_test_favorites(items: &[(&str, &str)]) -> Self {
        let aliases = crate::config::default_app_aliases();
        let apps = items
            .iter()
            .map(|(name, path)| App::new((*name).to_owned(), PathBuf::from(path), &aliases))
            .collect();
        let favorites = items.iter().map(|(_, path)| PathBuf::from(path)).collect();
        Self {
            apps,
            path_commands: HashMap::new(),
            favorites,
            pending: None,
            refreshed: Some(Instant::now()),
            unavailable: false,
        }
    }

    // No polling timer. Refresh on startup or a later wake, without holding
    // the UI or filename worker while Windows enumerates the Start menu.
    pub fn reload(&mut self, ctx: &egui::Context, config: &crate::config::AppConfig) {
        self.pending = None;
        self.refreshed = None;
        self.refresh(ctx, config);
    }
    pub fn refresh(&mut self, ctx: &egui::Context, config: &crate::config::AppConfig) {
        if self.pending.is_some()
            || self
                .refreshed
                .is_some_and(|t| t.elapsed() < Duration::from_secs(120))
        {
            return;
        }
        let aliases = config.app_aliases.clone();
        self.favorites = config.favorites.iter().cloned().collect();
        let portable = config.portable_apps.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.refreshed = Some(Instant::now());
        std::thread::spawn(move || {
            let path_commands = crate::platform::apps::scan_path_commands();
            let curated = crate::platform::apps::discover_command_tools(&path_commands);
            let portable_existing: Vec<PathBuf> =
                portable.into_iter().filter(|p| p.is_file()).collect();
            let result = crate::platform::apps::installed_with_targets()
                .or_else(|e| {
                    if portable_existing.is_empty() && curated.is_empty() {
                        Err(e)
                    } else {
                        Ok(Vec::new())
                    }
                })
                .map(|installed| {
                    build_catalog_snapshot(
                        installed,
                        portable_existing,
                        curated,
                        path_commands,
                        &aliases,
                    )
                });
            if tx.send(result).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some() && self.apps.is_empty()
    }

    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(Ok(snapshot)) => {
                self.apps = snapshot.apps;
                self.path_commands = snapshot.path_commands;
                self.unavailable = false;
            }
            _ => self.unavailable = true,
        }
        self.pending = None;
        true
    }

    pub fn suggestions(&self, ranking: &Ranking) -> Vec<UnifiedHit> {
        let mut used: Vec<_> = self
            .apps
            .iter()
            .filter_map(|app| {
                let favorite = self.favorites.contains(&app.path);
                let bonus = ranking.bonus(&app.path);
                (favorite || bonus > 0).then_some((Reverse((favorite, bonus)), app))
            })
            .collect();
        used.sort_unstable_by_key(|(score, app)| (*score, &app.name, &app.path));
        used.into_iter().take(4).map(|(_, app)| app.hit()).collect()
    }

    fn lookup_path_command<'a>(&'a self, keyword: &'a str) -> Option<(&'a str, &'a PathBuf)> {
        let trimmed = keyword.trim();
        if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
            return None;
        }
        let raw = trimmed.to_ascii_lowercase();
        let stem = raw
            .strip_suffix(".exe")
            .or_else(|| raw.strip_suffix(".com"))
            .or_else(|| raw.strip_suffix(".cmd"))
            .or_else(|| raw.strip_suffix(".bat"))
            .unwrap_or(&raw);
        if stem.len() < 2 {
            return None;
        }
        let p = self
            .path_commands
            .get(&raw)
            .or_else(|| self.path_commands.get(stem))?;
        let display = p
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.eq_ignore_ascii_case("msc"))
            .and_then(|_| p.file_name())
            .or_else(|| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed);
        Some((display, p))
    }

    pub fn search(&self, query: &UnifiedQuery, ranking: &Ranking, limit: usize) -> Vec<UnifiedHit> {
        let only_apps = query.intent == QueryIntent::AppsOnly;
        if !query.intent.searches_apps()
            || !query.extensions.is_empty()
            || query
                .keyword
                .contains(['\\', '/', ':', '!', '^', '$', '\''])
        {
            return Vec::new();
        }
        let q = compact(&query.keyword);
        let scoped = query.scope.is_some();
        let browse = only_apps && query.keyword.is_empty() && !scoped;
        if q.is_empty() && !browse {
            return Vec::new();
        }

        if scoped {
            let mut hits: Vec<(Reverse<u32>, &str, &Path, UnifiedHit)> = self
                .apps
                .iter()
                .filter_map(|app| {
                    if !app.terminal {
                        return None;
                    }
                    let score = app.score(&q, false).filter(|&s| s >= 440)?;
                    let favorite = if self.favorites.contains(&app.path) {
                        150
                    } else {
                        0
                    };
                    let weight = score + favorite + ranking.bonus(&app.path);
                    Some((
                        Reverse(weight),
                        app.name.as_str(),
                        app.path.as_path(),
                        app.hit(),
                    ))
                })
                .collect();
            if hits.is_empty() {
                if let Some((display_name, cmd_path)) = self.lookup_path_command(&query.keyword) {
                    let stem = path_stem_lower(cmd_path).unwrap_or_default();
                    if is_terminal_stem(&stem) {
                        let weight = 500 + ranking.bonus(cmd_path);
                        hits.push((
                            Reverse(weight),
                            display_name,
                            cmd_path.as_path(),
                            UnifiedHit::App {
                                name: display_name.to_owned(),
                                path: cmd_path.clone(),
                                alias: Some(cmd_path.display().to_string()),
                            },
                        ));
                    }
                }
            }
            hits.sort_unstable_by_key(|(score, name, path, _)| (*score, *name, *path));
            return hits
                .into_iter()
                .take(limit.min(3))
                .map(|(_, _, _, hit)| hit)
                .collect();
        }

        let partial = q.chars().count() >= if only_apps { 3 } else { 4 };
        let words: Vec<_> = query
            .keyword
            .split_whitespace()
            .map(compact)
            .filter(|s| !s.is_empty())
            .collect();
        let can_correct =
            (4..=32).contains(&q.len()) && query.keyword.bytes().all(|b| b.is_ascii_alphabetic());
        let mut has_exact = false;
        let mut matched_targets: HashSet<&str> = HashSet::new();
        let mut matches: Vec<(Reverse<u32>, &str, &Path, UnifiedHit)> = self
            .apps
            .iter()
            .filter_map(|app| {
                let favorite = if self.favorites.contains(&app.path) {
                    150
                } else {
                    0
                };
                if browse {
                    return Some((
                        Reverse(favorite + ranking.bonus(&app.path)),
                        app.name.as_str(),
                        app.path.as_path(),
                        app.hit(),
                    ));
                }
                let score = app.score(&q, partial).or_else(|| {
                    (words.len() > 1 && words.iter().all(|w| app.score(w, false).is_some()))
                        .then_some(330)
                });
                let learned =
                    || ranking.bonus(&app.path) + favorite + ranking.keyword_bonus(&q, &app.path);
                let weight = match score {
                    Some(600) => {
                        has_exact = true;
                        900 + learned()
                    }
                    Some(s) => {
                        if s >= 440 {
                            has_exact = true;
                        }
                        s + learned()
                    }
                    None if can_correct
                        && app.keys.iter().any(|k| typo(q.as_bytes(), k.as_bytes())) =>
                    {
                        100 + learned().min(99)
                    }
                    None => return None,
                };
                if let Some(t) = app.canonical_target_lower() {
                    matched_targets.insert(t);
                }
                matched_targets.insert(app.path_lower.as_str());
                Some((
                    Reverse(weight),
                    app.name.as_str(),
                    app.path.as_path(),
                    app.hit(),
                ))
            })
            .collect();

        if !browse && !has_exact {
            if let Some((display_name, cmd_path)) = self.lookup_path_command(&query.keyword) {
                let key = cmd_path.to_string_lossy().to_ascii_lowercase();
                if !matched_targets.contains(key.as_str()) {
                    let weight = 500 + ranking.bonus(cmd_path);
                    matches.push((
                        Reverse(weight),
                        display_name,
                        cmd_path.as_path(),
                        UnifiedHit::App {
                            name: display_name.to_owned(),
                            path: cmd_path.clone(),
                            alias: Some(cmd_path.display().to_string()),
                        },
                    ));
                }
            }
        }

        matches.sort_unstable_by_key(|(score, name, path, _)| (*score, *name, *path));
        // In mixed search do not fill the first rows with guesses.
        if !only_apps && can_correct {
            if matches.first().is_some_and(|(s, _, _, _)| s.0 < 200) {
                matches.truncate(1);
            } else {
                matches.retain(|(s, _, _, _)| s.0 >= 200);
            }
        }
        let limit = if only_apps {
            matches.len()
        } else if q.len() == 1 {
            limit.min(1)
        } else {
            limit.min(3)
        };
        matches
            .into_iter()
            .take(limit)
            .map(|(_, _, _, hit)| hit)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::query_parser::parse_query;
    use crate::engine::usage::Usage;
    use std::path::Path;

    fn catalog(names: &[&str]) -> Catalog {
        let aliases = crate::config::default_app_aliases();
        Catalog {
            apps: names
                .iter()
                .map(|&name| App::new(name.into(), name.into(), &aliases))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn favorite_and_learned_keyword_rank_in_context() {
        let mut apps = catalog(&["Arcade", "Arrow"]);
        let usage = Usage::open(Path::new(":memory:")).unwrap();
        let query = parse_query("ar", QueryIntent::Blended, None);
        let first = |catalog: &Catalog| {
            catalog.search(&query, &usage.snapshot(), 10)[0]
                .name()
                .to_owned()
        };
        assert_eq!(first(&apps), "Arcade");
        usage.record_choice(Path::new("Arrow"), "ar").unwrap();
        assert_eq!(first(&apps), "Arrow");
        apps.favorites.insert("Arcade".into());
        assert_eq!(first(&apps), "Arcade");
    }

    #[test]
    fn corrections_are_bounded_and_never_replace_an_exact_app() {
        let mut apps = catalog(&[
            "Google Chrome",
            "微信",
            "Armoury Crate",
            "Chrome Tools",
            "Chrome",
        ]);
        apps.favorites.insert("Chrome Tools".into());
        let find = |q| {
            apps.search(
                &parse_query(q, QueryIntent::Blended, None),
                &Ranking::default(),
                10,
            )
        };
        for q in ["chorme", "chrom", "chroome", "chrime"] {
            assert!(!find(q).is_empty(), "{q}");
        }
        assert_eq!(find("chrome")[0].name(), "Chrome");
        assert_eq!(find("weixni")[0].name(), "微信");
        assert_eq!(find("armory")[0].name(), "Armoury Crate");
        for q in ["chrxxe", "ch.ome", "f:chorme", "wz"] {
            assert!(find(q).is_empty(), "{q}");
        }
    }

    #[test]
    fn suggestions_only_include_favorites_or_enabled_usage() {
        let mut apps = catalog(&["Chrome", "微信", "Notepad"]);
        let usage = Usage::open(Path::new(":memory:")).unwrap();
        assert!(apps.suggestions(&usage.snapshot()).is_empty());
        apps.favorites.insert("微信".into());
        usage.record(Path::new("Chrome")).unwrap();
        usage.record(Path::new("private.txt")).unwrap();
        let list = apps.suggestions(&usage.snapshot());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name(), "微信");
        usage.set_enabled(false).unwrap();
        assert_eq!(apps.suggestions(&usage.snapshot()).len(), 1);
    }

    #[test]
    fn aliases_initials_and_filters() {
        let catalog = catalog(&[
            "Arke",
            "Armoury Crate",
            "微信",
            "Visual Studio Code",
            "Google Chrome",
        ]);
        let find = |q| {
            catalog.search(
                &parse_query(q, QueryIntent::Blended, None),
                &Ranking::default(),
                100,
            )
        };
        for q in [
            "ar",
            "AR",
            "arm",
            "Armoury Crate",
            "奥创",
            "华硕奥创",
            "ac",
            "aochuang",
            "hsac",
            "奥创 ar",
            "app: ar",
        ] {
            assert_eq!(find(q)[0].name(), "Armoury Crate", "{q}");
        }
        for q in ["wx", "微信", "weixin", "wechat"] {
            assert_eq!(find(q)[0].name(), "微信");
        }
        for q in ["vsc", "vs code"] {
            assert_eq!(find(q)[0].name(), "Visual Studio Code");
        }
        assert_eq!(find("chrome")[0].name(), "Google Chrome");
        for q in ["f:ar", "/ar", "ext:exe ar", "!ar", "ar.exe"] {
            assert!(find(q).is_empty(), "{q}");
        }
        let scoped = parse_query("ar", QueryIntent::Blended, Some(PathBuf::from("D:\\")));
        assert!(catalog.search(&scoped, &Ranking::default(), 100).is_empty());
    }

    #[test]
    fn browse_apps_without_an_input_prefers_used_items() {
        let catalog = catalog(&["Arke", "微信", "Armoury Crate"]);
        let usage = Usage::open(Path::new(":memory:")).unwrap();
        usage.record(Path::new("微信")).unwrap();
        for q in [
            parse_query("app:", QueryIntent::Blended, None),
            parse_query("", QueryIntent::AppsOnly, None),
        ] {
            let list = catalog.search(&q, &usage.snapshot(), 100);
            assert_eq!(list.len(), 3);
            assert_eq!(list[0].name(), "微信");
        }
        let empty = parse_query("", QueryIntent::Blended, None);
        assert!(catalog.search(&empty, &usage.snapshot(), 100).is_empty());
    }

    #[test]
    fn preference_can_learn_a_different_launcher() {
        let catalog = catalog(&["Arke", "Armoury Crate", "App Recovery"]);
        let usage = Usage::open(Path::new(":memory:")).unwrap();
        let query = parse_query("ar", QueryIntent::Blended, None);
        let first = || {
            catalog.search(&query, &usage.snapshot(), 100)[0]
                .name()
                .to_owned()
        };
        assert_eq!(first(), "Armoury Crate");
        usage.record(Path::new("Arke")).unwrap();
        assert_eq!(first(), "Arke");
        usage.set_enabled(false).unwrap();
        assert_eq!(first(), "Armoury Crate");
    }

    #[test]
    fn builtin_command_aliases_and_user_alias_priority() {
        let mut user_aliases = crate::config::default_app_aliases();
        user_aliases.insert("PowerShell 7 (x64)".into(), vec!["我的终端".into()]);
        let snap = build_catalog_snapshot(
            vec![
                crate::platform::apps::InstalledApp {
                    name: "PowerShell 7 (x64)".into(),
                    path: r"shell:AppsFolder\PowerShell7".into(),
                    target: Some(PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe")),
                },
                crate::platform::apps::InstalledApp {
                    name: "命令提示符".into(),
                    path: r"shell:AppsFolder\Cmd".into(),
                    target: Some(PathBuf::from(r"C:\Windows\System32\cmd.exe")),
                },
                crate::platform::apps::InstalledApp {
                    name: "终端".into(),
                    path: r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                    target: None,
                },
                crate::platform::apps::InstalledApp {
                    name: "注册表编辑器".into(),
                    path: r"shell:AppsFolder\Regedit".into(),
                    target: Some(PathBuf::from(r"C:\Windows\regedit.exe")),
                },
                crate::platform::apps::InstalledApp {
                    name: "任务管理器".into(),
                    path: r"shell:AppsFolder\Taskmgr".into(),
                    target: Some(PathBuf::from(r"C:\Windows\System32\Taskmgr.exe")),
                },
                crate::platform::apps::InstalledApp {
                    name: "远程桌面连接".into(),
                    path: r"shell:AppsFolder\Mstsc".into(),
                    target: Some(PathBuf::from(r"C:\Windows\System32\mstsc.exe")),
                },
            ],
            vec![],
            vec![],
            HashMap::new(),
            &user_aliases,
        );
        let catalog = Catalog {
            apps: snap.apps,
            path_commands: snap.path_commands,
            ..Default::default()
        };
        let find = |q| {
            catalog.search(
                &parse_query(q, QueryIntent::Blended, None),
                &Ranking::default(),
                10,
            )
        };
        let pwsh = find("pwsh");
        assert_eq!(pwsh[0].name(), "PowerShell 7 (x64)");
        // User alias keeps subtitle priority over built-in aliases.
        assert!(matches!(
            &pwsh[0],
            UnifiedHit::App { alias: Some(a), .. } if a == "我的终端"
        ));
        assert_eq!(find("cmd")[0].name(), "命令提示符");
        assert_eq!(find("wt")[0].name(), "终端");
        assert_eq!(find("regedit")[0].name(), "注册表编辑器");
        assert_eq!(find("taskmgr")[0].name(), "任务管理器");
        assert_eq!(find("mstsc")[0].name(), "远程桌面连接");
    }

    #[test]
    fn curated_tools_dedup_against_apps_folder() {
        let snap = build_catalog_snapshot(
            vec![
                crate::platform::apps::InstalledApp {
                    name: "PowerShell 7 (x64)".into(),
                    path: r"shell:AppsFolder\PowerShell7".into(),
                    target: Some(PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe")),
                },
                crate::platform::apps::InstalledApp {
                    name: "终端".into(),
                    path: r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                    target: None,
                },
            ],
            vec![],
            vec![
                crate::platform::apps::DiscoveredTool {
                    name: "PowerShell 7".into(),
                    path: PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                    primary_cmd: "pwsh",
                    aliases: &["pwsh", "ps7", "powershell"],
                    terminal: true,
                },
                crate::platform::apps::DiscoveredTool {
                    name: "Windows Terminal".into(),
                    path: PathBuf::from(r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\wt.exe"),
                    primary_cmd: "wt",
                    aliases: &["wt", "terminal", "终端"],
                    terminal: true,
                },
                crate::platform::apps::DiscoveredTool {
                    name: "命令提示符".into(),
                    path: PathBuf::from(r"C:\Windows\System32\cmd.exe"),
                    primary_cmd: "cmd",
                    aliases: &["cmd", "Command Prompt"],
                    terminal: true,
                },
            ],
            HashMap::new(),
            &crate::config::default_app_aliases(),
        );
        let names: Vec<_> = snap.apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["PowerShell 7 (x64)", "终端", "命令提示符"]);
    }

    #[test]
    fn path_fallback_is_exact_only_and_skips_existing_exact_match() {
        let mut path_commands = HashMap::new();
        path_commands.insert("wezterm".into(), PathBuf::from(r"C:\Tools\WezTerm.exe"));
        path_commands.insert(
            "services.msc".into(),
            PathBuf::from(r"C:\Windows\System32\services.msc"),
        );
        path_commands.insert(
            "services".into(),
            PathBuf::from(r"C:\Windows\System32\services.msc"),
        );
        path_commands.insert(
            "pwsh".into(),
            PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        );
        path_commands.insert("w".into(), PathBuf::from(r"C:\Tools\w.exe"));
        let aliases = crate::config::default_app_aliases();
        let catalog = Catalog {
            apps: vec![App::new_with_meta(
                "PowerShell 7 (x64)".into(),
                r"shell:AppsFolder\PowerShell7".into(),
                Some(PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe")),
                &["pwsh"],
                true,
                &aliases,
            )],
            path_commands,
            ..Default::default()
        };
        let find = |q| {
            catalog.search(
                &parse_query(q, QueryIntent::Blended, None),
                &Ranking::default(),
                10,
            )
        };
        let wez = find("wezterm");
        assert_eq!(wez.len(), 1);
        assert_eq!(wez[0].name(), "WezTerm");
        assert_eq!(find("services.msc")[0].name(), "services.msc");
        assert!(find("wezt").is_empty());
        assert!(find("w").is_empty());
        let pwsh = find("pwsh");
        assert_eq!(pwsh.len(), 1);
        assert_eq!(pwsh[0].name(), "PowerShell 7 (x64)");
    }

    #[test]
    fn locked_scope_matches_only_exact_terminals() {
        let aliases = crate::config::default_app_aliases();
        let mut path_commands = HashMap::new();
        path_commands.insert("wezterm".into(), PathBuf::from(r"C:\Tools\wezterm.exe"));
        let catalog = Catalog {
            apps: vec![
                App::new_with_meta(
                    "PowerShell 7 (x64)".into(),
                    r"shell:AppsFolder\PowerShell7".into(),
                    Some(PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe")),
                    &["pwsh"],
                    true,
                    &aliases,
                ),
                App::new_with_meta(
                    "命令提示符".into(),
                    PathBuf::from(r"C:\Windows\System32\cmd.exe"),
                    Some(PathBuf::from(r"C:\Windows\System32\cmd.exe")),
                    &["cmd"],
                    true,
                    &aliases,
                ),
                App::new_with_meta(
                    "Google Chrome".into(),
                    r"shell:AppsFolder\Chrome".into(),
                    Some(PathBuf::from(r"C:\Chrome\chrome.exe")),
                    &["chrome"],
                    false,
                    &aliases,
                ),
            ],
            path_commands,
            ..Default::default()
        };
        let find = |q| {
            catalog.search(
                &parse_query(q, QueryIntent::Blended, Some(PathBuf::from(r"D:\code"))),
                &Ranking::default(),
                10,
            )
        };
        assert_eq!(find("pwsh")[0].name(), "PowerShell 7 (x64)");
        assert_eq!(find("cmd")[0].name(), "命令提示符");
        assert_eq!(find("wezterm")[0].name(), "wezterm");
        assert!(find("chrome").is_empty());
        assert!(find("p").is_empty());
        assert!(find("c").is_empty());
    }

    #[test]
    #[ignore = "uses the current Windows application catalog"]
    fn local_app_ranking() {
        let aliases = crate::config::default_app_aliases();
        let catalog = Catalog {
            apps: crate::platform::apps::installed()
                .unwrap()
                .into_iter()
                .map(|(name, path)| App::new(name, path, &aliases))
                .collect(),
            ..Default::default()
        };
        for q in [
            "ar", "arm", "奥创", "ac", "aochuang", "微信", "wx", "chrome", "vsc", "app: ar",
        ] {
            let query = parse_query(q, QueryIntent::Blended, None);
            let start = Instant::now();
            let hits = catalog.search(&query, &Ranking::default(), 100);
            println!(
                "{q} {:?} {:?}",
                start.elapsed(),
                hits.iter().map(|h| h.name()).collect::<Vec<_>>()
            );
            if matches!(q, "ar" | "arm" | "奥创")
                && catalog.apps.iter().any(|a| a.name == "Armoury Crate")
            {
                assert_eq!(hits[0].name(), "Armoury Crate");
            }
        }
    }
}
