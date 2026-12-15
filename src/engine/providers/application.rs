use super::{ExecutionMode, ProviderOutput, ProviderRequest, ProviderSource, SearchProvider};
use crate::engine::apps::Catalog;
use crate::engine::usage::Ranking;
use crate::model::{UnifiedHit, UnifiedQuery};

pub struct ApplicationProvider<'a> {
    catalog: &'a Catalog,
    ranking: &'a Ranking,
}

impl<'a> ApplicationProvider<'a> {
    pub fn new(catalog: &'a Catalog, ranking: &'a Ranking) -> Self {
        Self { catalog, ranking }
    }

    pub fn suggestions(&self) -> Vec<UnifiedHit> {
        self.catalog.suggestions(self.ranking)
    }
}

impl SearchProvider for ApplicationProvider<'_> {
    fn source(&self) -> ProviderSource {
        ProviderSource::Application
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Immediate
    }

    // Keep the last successful catalog usable if a Windows refresh fails.
    fn supports(&self, query: &UnifiedQuery) -> bool {
        query.intent.searches_apps()
    }

    fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput> {
        if req.cancel.is_cancelled() || !self.supports(req.query) {
            return Ok(ProviderOutput::empty(self.source()));
        }
        let hits = self.catalog.search(req.query, self.ranking, req.limit);
        Ok(ProviderOutput {
            source: self.source(),
            hits,
            notice: None,
        })
    }
}
