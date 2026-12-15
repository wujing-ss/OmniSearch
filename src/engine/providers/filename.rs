use super::{ExecutionMode, ProviderOutput, ProviderRequest, ProviderSource, SearchProvider};
use crate::engine::local_index::LocalIndexEngine;
use crate::engine::ranking::include_index_location;
use crate::model::UnifiedQuery;
use std::path::PathBuf;
use std::sync::Arc;

pub struct FilenameProvider {
    files: Arc<LocalIndexEngine>,
    db_path: PathBuf,
}

impl FilenameProvider {
    pub fn new(files: Arc<LocalIndexEngine>, db_path: PathBuf) -> Self {
        Self { files, db_path }
    }
}

impl SearchProvider for FilenameProvider {
    fn source(&self) -> ProviderSource {
        ProviderSource::Filename
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::FilenameStage
    }

    fn supports(&self, query: &UnifiedQuery) -> bool {
        query.intent.searches_filenames()
    }

    fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput> {
        if req.cancel.is_cancelled() || !self.supports(req.query) {
            return Ok(ProviderOutput::empty(self.source()));
        }
        let mut hits = self.files.search_cancellable(
            &req.query.keyword,
            req.query.scope.as_ref(),
            &req.query.extensions,
            req.limit,
            || req.cancel.is_cancelled(),
        );
        if req.cancel.is_cancelled() {
            return Ok(ProviderOutput::empty(self.source()));
        }
        include_index_location(&mut hits, &self.db_path, req.query, req.limit);
        Ok(ProviderOutput {
            source: self.source(),
            hits,
            notice: None,
        })
    }
}
