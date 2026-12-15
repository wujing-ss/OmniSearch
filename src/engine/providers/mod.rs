pub mod application;
pub mod content;
pub mod filename;
pub mod image_text;
pub mod image_visual;

use crate::model::{UnifiedHit, UnifiedQuery};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderSource {
    Application,
    Filename,
    Content,
    ImageText,
    ImageVisual,
}

#[derive(Default)]
pub struct StageOutput {
    pub hits: Vec<UnifiedHit>,
    pub notice: Option<String>,
}

// Borrow the stage's providers so the UI can use its thread-local application
// catalog without cloning it or forcing it behind a cross-thread lock.
pub struct ProviderRegistry<'a>(pub &'a [&'a dyn SearchProvider]);

impl ProviderRegistry<'_> {
    pub fn search_stage(&self, mode: ExecutionMode, req: &ProviderRequest<'_>) -> StageOutput {
        let mut result = StageOutput::default();
        for &provider in self.0 {
            if req.cancel.is_cancelled() {
                return StageOutput::default();
            }
            if provider.execution_mode() != mode
                || !provider.supports(req.query)
                || !provider.is_enabled()
            {
                continue;
            }
            let source = provider.source();
            let output = match provider.search(req) {
                Ok(output) => output,
                Err(err) => {
                    let prefix = match source {
                        ProviderSource::Application => "应用检索失败",
                        ProviderSource::Filename => "文件名检索失败",
                        ProviderSource::ImageText => "图片文字检索失败",
                        ProviderSource::Content => "正文检索失败",
                        ProviderSource::ImageVisual => "画面检索失败",
                    };
                    result.notice = Some(format!("{prefix}：{err}"));
                    continue;
                }
            };
            debug_assert_eq!(output.source, source);
            if result.notice.is_none() {
                result.notice = output.notice;
            }
            if result.hits.is_empty() {
                result.hits = output.hits;
            } else {
                for hit in output.hits {
                    if result.hits.len() >= req.limit {
                        break;
                    }
                    if !result.hits.iter().any(|h| h.path() == hit.path()) {
                        result.hits.push(hit);
                    }
                }
            }
            result.hits.truncate(req.limit);
        }
        if req.cancel.is_cancelled() {
            return StageOutput::default();
        }
        result
    }
}

pub trait AsyncSearchProvider {
    fn submit(&self, request_id: u64, query: &UnifiedQuery) -> bool;
    fn poll(&self) -> Option<(u64, ProviderOutput)>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Immediate,
    FilenameStage,
    ContentStage,
}

#[derive(Clone)]
pub struct CancelToken {
    latest: Arc<AtomicU64>,
    request_id: u64,
}

impl CancelToken {
    pub fn new(latest: Arc<AtomicU64>, request_id: u64) -> Self {
        Self { latest, request_id }
    }

    pub fn never() -> Self {
        Self {
            latest: Arc::new(AtomicU64::new(0)),
            request_id: 0,
        }
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.latest.load(Ordering::Acquire) != self.request_id
    }
}

pub struct ProviderRequest<'a> {
    pub query: &'a UnifiedQuery,
    pub limit: usize,
    pub cancel: &'a CancelToken,
}

#[derive(Debug, Clone)]
pub struct ProviderOutput {
    pub source: ProviderSource,
    pub hits: Vec<UnifiedHit>,
    pub notice: Option<String>,
}

impl ProviderOutput {
    pub fn empty(source: ProviderSource) -> Self {
        Self {
            source,
            hits: Vec::new(),
            notice: None,
        }
    }

    pub fn with_notice(source: ProviderSource, notice: impl Into<String>) -> Self {
        Self {
            source,
            hits: Vec::new(),
            notice: Some(notice.into()),
        }
    }
}

pub trait SearchProvider {
    fn source(&self) -> ProviderSource;
    fn execution_mode(&self) -> ExecutionMode;

    fn is_enabled(&self) -> bool {
        true
    }

    fn supports(&self, query: &UnifiedQuery) -> bool;

    fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput>;
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(&'static str);
    impl SearchProvider for Fixture {
        fn source(&self) -> ProviderSource {
            ProviderSource::Filename
        }
        fn execution_mode(&self) -> ExecutionMode {
            ExecutionMode::FilenameStage
        }
        fn supports(&self, _: &UnifiedQuery) -> bool {
            true
        }
        fn is_enabled(&self) -> bool {
            self.0 != "disabled"
        }
        fn search(&self, req: &ProviderRequest<'_>) -> anyhow::Result<ProviderOutput> {
            match self.0 {
                "error" => anyhow::bail!("fixture error"),
                "cancel" => {
                    req.cancel.latest.fetch_add(1, Ordering::Release);
                }
                "disabled" => panic!("disabled provider ran"),
                _ => {}
            }
            let mut out = ProviderOutput::empty(self.source());
            out.hits.push(UnifiedHit::App {
                name: self.0.into(),
                path: self.0.into(),
                alias: None,
            });
            Ok(out)
        }
    }

    #[test]
    fn stages_filter_merge_limit_and_cancel() {
        let req = ProviderRequest {
            query: &UnifiedQuery {
                intent: crate::model::QueryIntent::Blended,
                keyword: "test".into(),
                scope: None,
                extensions: vec![],
            },
            limit: 2,
            cancel: &CancelToken::never(),
        };
        let registry = ProviderRegistry(&[
            &Fixture("disabled"),
            &Fixture("error"),
            &Fixture("a"),
            &Fixture("a"),
            &Fixture("b"),
            &Fixture("c"),
        ]);
        let skipped = registry.search_stage(ExecutionMode::Immediate, &req);
        assert!(skipped.hits.is_empty() && skipped.notice.is_none());
        let output = registry.search_stage(ExecutionMode::FilenameStage, &req);
        assert!(output.notice.unwrap().contains("fixture error"));
        assert_eq!(
            output.hits.iter().map(UnifiedHit::name).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let cancelled = ProviderRegistry(&[&Fixture("a"), &Fixture("cancel")])
            .search_stage(ExecutionMode::FilenameStage, &req);
        assert!(cancelled.hits.is_empty());
    }
}
