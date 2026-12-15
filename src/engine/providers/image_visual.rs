use super::{AsyncSearchProvider, ProviderOutput, ProviderSource};
use crate::clip::Service;
use crate::model::{QueryIntent, UnifiedQuery};

pub struct ImageVisualProvider<'a> {
    service: &'a Service,
}

impl<'a> ImageVisualProvider<'a> {
    pub fn new(service: &'a Service) -> Self {
        Self { service }
    }

    fn is_enabled(&self) -> bool {
        self.service.is_active()
    }

    fn supports(&self, query: &UnifiedQuery) -> bool {
        query.intent == QueryIntent::Images && !query.keyword.is_empty()
    }
}

impl AsyncSearchProvider for ImageVisualProvider<'_> {
    fn submit(&self, request_id: u64, query: &UnifiedQuery) -> bool {
        if !self.is_enabled() || !self.supports(query) {
            return false;
        }
        self.service.query(request_id, query)
    }

    fn poll(&self) -> Option<(u64, ProviderOutput)> {
        let (request_id, hits, notice) = self.service.poll()?;
        Some((
            request_id,
            ProviderOutput {
                source: ProviderSource::ImageVisual,
                hits,
                notice,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ranking::filter_visual_hits;
    use std::path::PathBuf;

    #[test]
    fn visual_provider_gating_and_dynamic_score_cutoff() {
        let svc = Service::default();
        let provider = ImageVisualProvider::new(&svc);
        assert!(!provider.is_enabled());

        let img_q = UnifiedQuery {
            intent: QueryIntent::Images,
            keyword: "猫咪".into(),
            extensions: vec!["png".into()],
            scope: None,
        };
        let empty_img_q = UnifiedQuery {
            keyword: String::new(),
            ..img_q.clone()
        };
        let blended_q = UnifiedQuery {
            intent: QueryIntent::Blended,
            ..img_q.clone()
        };

        assert!(provider.supports(&img_q));
        assert!(!provider.supports(&empty_img_q));
        assert!(!provider.supports(&blended_q));
        assert!(!provider.submit(1, &img_q));

        // Top score 0.43 => cutoff max(0.36, 0.43 - 0.04) ≈ 0.39
        let filtered = filter_visual_hits(vec![
            (PathBuf::from(r"D:\pics\cat1.png"), 0.43),
            (PathBuf::from(r"D:\pics\cat2.png"), 0.395),
            (PathBuf::from(r"D:\pics\cat3.png"), 0.385),
        ]);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name(), "cat1.png");
        assert_eq!(filtered[1].name(), "cat2.png");

        // Top score 0.38 => cutoff max(0.36, 0.34) = 0.36
        let floor_filtered = filter_visual_hits(vec![
            (PathBuf::from(r"D:\pics\sunset.jpg"), 0.38),
            (PathBuf::from(r"D:\pics\beach.jpg"), 0.36),
            (PathBuf::from(r"D:\pics\blur.jpg"), 0.35),
        ]);
        assert_eq!(floor_filtered.len(), 2);
    }
}
