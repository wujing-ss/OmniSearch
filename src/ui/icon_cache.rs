use crate::platform::shell_icon::{self, IconCacheKey, RawRgbaIcon};
use egui::{ColorImage, Context, TextureHandle, TextureId, TextureOptions};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};

const MAX_ICONS: usize = 96;
const MAX_IN_FLIGHT: usize = 16;

struct CachedEntry {
    texture: Option<TextureHandle>,
    last_used: u64,
}

type Pixels = (IconCacheKey, Option<RawRgbaIcon>);
struct IconWorker {
    requests: Sender<IconCacheKey>,
    results: Receiver<Pixels>,
}

impl IconWorker {
    fn start(ctx: Context, image: bool) -> Self {
        let (requests, src) = mpsc::channel();
        let (dst, results) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name(
                if image {
                    "omnisearch-thumbnail"
                } else {
                    "omnisearch-icon"
                }
                .into(),
            )
            .spawn(move || {
                let _com = (!image).then(crate::platform::ComStaGuard::enter);
                let mut initialized = !image;
                while let Ok(key) = src.recv() {
                    if !initialized {
                        initialized = crate::ocr::initialize().is_ok();
                    }
                    let pixels = shell_icon::extract_icon_rgba(&key);
                    if dst.send((key, pixels)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        Self { requests, results }
    }
}

pub struct IconTextureCache {
    shell: Option<IconWorker>,
    images: Option<IconWorker>,
    ctx: Context,

    entries: HashMap<IconCacheKey, CachedEntry>,
    in_flight: HashSet<IconCacheKey>,
    tick: u64,
}

impl IconTextureCache {
    pub fn new(ctx: Context) -> Self {
        Self {
            shell: None,
            images: None,
            ctx,
            entries: HashMap::new(),
            in_flight: HashSet::new(),
            tick: 0,
        }
    }

    pub fn trim(&mut self) {
        // Dropping the receiver discards queued pixels and stops the old
        // worker on its next send. A new session never sees stale thumbnails.
        self.images = None;
        self.shell = None;
        self.in_flight.clear();
        self.entries
            .retain(|k, _| !matches!(k, IconCacheKey::Image(_)));
        evict_lru(&mut self.entries, 16, |e| e.last_used);
    }

    pub fn drain_ready(&mut self, ctx: &Context) {
        let images = self.images.iter().flat_map(|w| w.results.try_iter());
        for (key, raw_opt) in self
            .shell
            .iter()
            .flat_map(|w| w.results.try_iter())
            .chain(images)
        {
            self.in_flight.remove(&key);
            self.tick = self.tick.saturating_add(1);
            let last_used = self.tick;

            let texture = raw_opt.and_then(|raw| {
                if raw.width == 0 || raw.height == 0 || raw.rgba.len() != raw.width * raw.height * 4
                {
                    return None;
                }
                let image = ColorImage::from_rgba_unmultiplied([raw.width, raw.height], &raw.rgba);
                let tex_name = format!("shell_icon_{}_{}", last_used, self.entries.len());
                Some(ctx.load_texture(tex_name, image, TextureOptions::LINEAR))
            });

            self.entries.insert(key, CachedEntry { texture, last_used });
            evict_lru(&mut self.entries, MAX_ICONS, |e| e.last_used);
        }
    }

    pub fn thumbnail(&mut self, path: &std::path::Path) -> Option<(TextureId, egui::Vec2)> {
        let key = IconCacheKey::Image(path.to_owned());
        let tex = self.get_or_request(key.clone())?;
        Some((tex, self.entries.get(&key)?.texture.as_ref()?.size_vec2()))
    }

    pub fn get_or_request(&mut self, key: IconCacheKey) -> Option<TextureId> {
        self.tick = self.tick.saturating_add(1);
        let now = self.tick;

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = now;
            return entry.texture.as_ref().map(|t| t.id());
        }

        let image = matches!(key, IconCacheKey::Image(_));
        let worker = if image {
            &mut self.images
        } else {
            &mut self.shell
        };
        let sender = &worker
            .get_or_insert_with(|| IconWorker::start(self.ctx.clone(), image))
            .requests;
        if self.in_flight.len() < MAX_IN_FLIGHT
            && self.in_flight.insert(key.clone())
            && sender.send(key.clone()).is_err()
        {
            self.in_flight.remove(&key);
        }
        None
    }
}

fn evict_lru<V>(
    entries: &mut HashMap<IconCacheKey, V>,
    limit: usize,
    last_used: impl Fn(&V) -> u64,
) {
    if entries.len() <= limit {
        return;
    }
    let mut ticks: Vec<_> = entries.values().map(&last_used).collect();
    let remove = ticks.len() - limit;
    let cutoff = *ticks.select_nth_unstable(remove - 1).1;
    entries.retain(|_, entry| last_used(entry) > cutoff);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn hide_drops_queued_pixels_and_worker_channels() {
        let mut cache = IconTextureCache::new(Context::default());
        let (tx, results) = mpsc::channel();
        let (requests, rx) = mpsc::channel();
        cache.images = Some(IconWorker { requests, results });
        let key = IconCacheKey::Image("a.png".into());
        cache.in_flight.insert(key.clone());
        cache.trim();
        assert!(cache.in_flight.is_empty());
        assert!(tx.send((key, None)).is_err());
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
    #[test]
    fn lru_bounds_extensions_and_paths_together() {
        let mut map = HashMap::new();
        for i in 0..128 {
            map.insert(
                IconCacheKey::ByPath(PathBuf::from(format!("app_{i}.exe"))),
                i * 2,
            );
            map.insert(IconCacheKey::ByExt(format!("ext{i}")), i * 2 + 1);
        }
        evict_lru(&mut map, MAX_ICONS, |ts| *ts);
        assert_eq!(map.len(), MAX_ICONS);
        assert!(map.values().all(|ts| *ts >= 256 - MAX_ICONS as u64));
    }
}
