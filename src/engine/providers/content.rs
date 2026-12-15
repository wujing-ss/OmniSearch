use super::{ExecutionMode, ProviderOutput, ProviderRequest, ProviderSource, SearchProvider};
use crate::engine::fts_index::FtsIndexEngine;
use crate::engine::ranking::rank_content_hits;
use crate::engine::usage::Usage;
use crate::model::{QueryIntent, UnifiedQuery};
use std::sync::Arc;

pub struct ContentProvider {
    fts: Arc<FtsIndexEngine>,
    usage: Arc<Usage>,
}

impl ContentProvider {
    pub fn new(fts: Arc<FtsIndexEngine>, usage: Arc<Usage>) -> Self {
        Self { fts, usage }
    }
}

impl SearchProvider for ContentProvider {
    fn source(&self) -> ProviderSource {
        ProviderSource::Content
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::ContentStage
    }

    fn supports(&self, query: &UnifiedQuery) -> bool {
        matches!(
            query.intent,
            QueryIntent::Blended | QueryIntent::ContentOnly
        )
    }

    fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput> {
        if req.cancel.is_cancelled() || !self.supports(req.query) {
            return Ok(ProviderOutput::empty(self.source()));
        }
        let q = req.query;
        if q.keyword.chars().nth(1).is_none() {
            if q.intent == QueryIntent::ContentOnly {
                return Ok(ProviderOutput::with_notice(
                    self.source(),
                    "正文检索请至少输入 2 个字符",
                ));
            }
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
