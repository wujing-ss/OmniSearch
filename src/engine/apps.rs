use super::usage::Ranking;
use crate::config::AppAliases;
use crate::model::{QueryIntent, UnifiedHit, UnifiedQuery};
use pinyin::ToPinyin;
use std::cmp::Reverse;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

struct App {
    name: String,
    path: PathBuf,
    alias: Option<String>,
    exact_aliases: Vec<String>,
    keys: Vec<String>,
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
    fn new(name: String, path: PathBuf, aliases: &AppAliases) -> Self {
        let mut keys = Vec::new();
        keys_for(&name, &mut keys);
        let aliases = aliases.get(&name).map_or(&[][..], Vec::as_slice);
        for alias in aliases {
            keys_for(alias, &mut keys);
        }
        let alias = aliases.first().cloned();
        let mut unique = Vec::new();
        for key in keys {
            if !key.is_empty() && !unique.contains(&key) {
                unique.push(key);
            }
        }
        Self {
            name,
            path,
            alias,
            exact_aliases: aliases.iter().map(|s| compact(s)).collect(),
            keys: unique,
        }
    }

    fn hit(&self) -> UnifiedHit {
        UnifiedHit::App {
            name: self.name.clone(),
            path: self.path.clone(),
            alias: self.alias.clone(),
        }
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
    favorites: Vec<PathBuf>,
    pending: Option<Receiver<anyhow::Result<Vec<App>>>>,
    refreshed: Option<Instant>,
    pub unavailable: bool,
}

impl Catalog {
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
        self.favorites = config.favorites.clone();
        let portable = config.portable_apps.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.refreshed = Some(Instant::now());
        std::thread::spawn(move || {
            let result = crate::platform::apps::installed()
                .or_else(|e| {
                    if portable.is_empty() {
                        Err(e)
                    } else {
                        Ok(Vec::new())
                    }
                })
                .map(|mut items| {
                    for path in portable {
                        if path.is_file() && !items.iter().any(|(_, p)| p == &path) {
                            if let Some(name) = path.file_stem() {
                                items.push((name.to_string_lossy().into_owned(), path));
                            }
                        }
                    }
                    items
                        .into_iter()
                        .map(|(name, path)| App::new(name, path, &aliases))
                        .collect()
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
            Ok(Ok(apps)) => {
                self.apps = apps;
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

    pub fn search(&self, query: &UnifiedQuery, ranking: &Ranking, limit: usize) -> Vec<UnifiedHit> {
        let only_apps = query.intent == QueryIntent::AppsOnly;
        if !query.intent.searches_apps()
            || query.scope.is_some()
            || !query.extensions.is_empty()
            || query
                .keyword
                .contains(['\\', '/', ':', '!', '^', '$', '\''])
        {
            return Vec::new();
        }
        let q = compact(&query.keyword);
        let browse = only_apps && query.keyword.is_empty();
        if q.is_empty() && !browse {
            return Vec::new();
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
        let mut matches: Vec<_> = self
            .apps
            .iter()
            .filter_map(|app| {
                let favorite = if self.favorites.contains(&app.path) {
                    150
                } else {
                    0
                };
                if browse {
                    return Some((Reverse(favorite + ranking.bonus(&app.path)), app));
                }
                let score = app.score(&q, partial).or_else(|| {
                    (words.len() > 1 && words.iter().all(|w| app.score(w, false).is_some()))
                        .then_some(330)
                });
                let learned =
                    || ranking.bonus(&app.path) + favorite + ranking.keyword_bonus(&q, &app.path);
                let weight = match score {
                    Some(600) => 900 + learned(),
                    Some(s) => s + learned(),
                    None if can_correct
                        && app.keys.iter().any(|k| typo(q.as_bytes(), k.as_bytes())) =>
                    {
                        100 + learned().min(99)
                    }
                    None => return None,
                };
                Some((Reverse(weight), app))
            })
            .collect();
        matches.sort_unstable_by_key(|(score, app)| (*score, &app.name, &app.path));
        // In mixed search do not fill the first rows with guesses.
        if !only_apps && can_correct {
            if matches.first().is_some_and(|(s, _)| s.0 < 200) {
                matches.truncate(1);
            } else {
                matches.retain(|(s, _)| s.0 >= 200);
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
            .map(|(_, app)| app.hit())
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
        apps.favorites.push("Arcade".into());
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
        apps.favorites.push("Chrome Tools".into());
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
        apps.favorites.push("微信".into());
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
