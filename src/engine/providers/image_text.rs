use super::{ExecutionMode, ProviderOutput, ProviderRequest, ProviderSource, SearchProvider};
use crate::engine::fts_index::FtsIndexEngine;
use crate::engine::ranking::rank_content_hits;
use crate::engine::usage::Usage;
use crate::model::{QueryIntent, UnifiedQuery};
use std::sync::Arc;

pub struct ImageTextProvider {
    fts: Arc<FtsIndexEngine>,
    usage: Arc<Usage>,
}

impl ImageTextProvider {
    pub fn new(fts: Arc<FtsIndexEngine>, usage: Arc<Usage>) -> Self {
        Self { fts, usage }
    }
}

impl SearchProvider for ImageTextProvider {
    fn source(&self) -> ProviderSource {
        ProviderSource::ImageText
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::ContentStage
    }

    fn is_enabled(&self) -> bool {
        self.fts.ocr_enabled()
    }

    fn supports(&self, query: &UnifiedQuery) -> bool {
        query.intent == QueryIntent::Images
    }

    fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput> {
        if req.cancel.is_cancelled() || !self.supports(req.query) {
            return Ok(ProviderOutput::empty(self.source()));
        }
        let q = req.query;
        if q.keyword.chars().nth(1).is_none() {
            return Ok(ProviderOutput::empty(self.source()));
        }
        let mut hits = self.fts.search_cancellable(
            &q.keyword,
            q.scope.as_deref(),
            &q.extensions,
            req.limit,
            || req.cancel.is_cancelled(),
        )?;
        rank_content_hits(&self.usage.snapshot(), &mut hits);
        Ok(ProviderOutput {
            source: self.source(),
            hits,
            notice: None,
        })
    }
}
