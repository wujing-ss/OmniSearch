use crate::model::UnifiedHit;
use std::collections::HashMap;
use std::path::PathBuf;

/// Manages merged search hits while anchoring selection across async content arrivals.
#[derive(Debug, Default)]
pub struct ResultListState {
    pub hits: Vec<UnifiedHit>,
    pub selected_idx: usize,
    selected_path: Option<PathBuf>,
    pub user_navigated: bool,
}

impl ResultListState {
    fn select_first(&mut self) {
        self.selected_idx = 0;
        self.selected_path = self.hits.first().map(|hit| hit.path().clone());
    }

    pub fn reset(&mut self) {
        self.hits.clear();
        self.select_first();
        self.user_navigated = false;
    }

    pub fn set_filename_hits(&mut self, hits: Vec<UnifiedHit>) {
        self.hits = hits;
        self.select_first();
        self.user_navigated = false;
    }

    // App matches are available before the filesystem search finishes.
    // Preserve a user's selection and suppress duplicate shortcuts only for
    // this blended result set. Filename-only mode still exposes every file.
    pub fn merge_filename_hits(&mut self, mut files: Vec<UnifiedHit>, limit: usize) {
        let apps = self
            .hits
            .iter()
            .take_while(|h| matches!(h, UnifiedHit::App { .. }))
            .count();
        if apps == 0 {
            self.set_filename_hits(files);
            return;
        }
        self.hits.truncate(apps);
        files.retain(|file| {
            let UnifiedHit::Filename { ext, path, .. } = file else {
                return true;
            };
            if !matches!(ext.as_str(), "lnk" | "exe" | "appref-ms") {
                return true;
            }
            !path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| {
                    self.hits
                        .iter()
                        .any(|app| app.name().eq_ignore_ascii_case(stem))
                })
        });
        self.hits
            .extend(files.into_iter().take(limit.saturating_sub(apps)));
    }

    pub fn append_visual_hits(&mut self, hits: Vec<UnifiedHit>) {
        let first = self.hits.is_empty();
        for hit in hits {
            if !self.hits.iter().any(|h| h.path() == hit.path()) {
                self.hits.push(hit);
            }
        }
        if first {
            self.select_first();
        }
    }

    pub fn merge_content_hits(&mut self, content_hits: Vec<UnifiedHit>) {
        if content_hits.is_empty() {
            return;
        }
        let mut positions: HashMap<_, _> = self
            .hits
            .iter()
            .enumerate()
            .map(|(i, hit)| (hit.path().clone(), i))
            .collect();
        for hit in content_hits {
            let UnifiedHit::Content { path, .. } = &hit else {
                continue;
            };
            if let Some(&idx) = positions.get(path) {
                if let (
                    UnifiedHit::Filename {
                        content_snippet, ..
                    },
                    UnifiedHit::Content { snippet, .. },
                ) = (&mut self.hits[idx], hit)
                {
                    content_snippet.get_or_insert(snippet);
                }
            } else {
                positions.insert(path.clone(), self.hits.len());
                self.hits.push(hit);
            }
        }

        // Keep the user's selection when asynchronous content arrives.
        if self.user_navigated {
            if let Some(&idx) = self
                .selected_path
                .as_ref()
                .and_then(|path| positions.get(path))
            {
                self.selected_idx = idx;
                return;
            }
        }
        self.select_first();
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            self.select_first();
            return;
        }
        let next = self.selected_idx.saturating_add_signed(delta);
        self.select_index(next.min(self.hits.len() - 1));
    }

    pub fn select_index(&mut self, idx: usize) {
        if idx < self.hits.len() {
            self.selected_idx = idx;
            self.selected_path = Some(self.hits[idx].path().clone());
            self.user_navigated = true;
        }
    }

    pub fn selected_hit(&self) -> Option<&UnifiedHit> {
        self.hits.get(self.selected_idx)
    }

    #[cfg(test)]
    pub(crate) fn selected_path(&self) -> Option<&PathBuf> {
        self.selected_path.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_source_merge_dedups_and_keeps_selection_stable() {
        let mut list = ResultListState::default();
        // Stage 1: Application hits
        list.set_filename_hits(vec![UnifiedHit::App {
            name: "Chrome".into(),
            path: PathBuf::from(r"shell:AppsFolder\Chrome"),
            alias: Some("谷歌浏览器".into()),
        }]);

        // Stage 2: Filename hits (should suppress Chrome.lnk shortcut, keep other files)
        list.merge_filename_hits(
            vec![
                UnifiedHit::Filename {
                    name: "Chrome.lnk".into(),
                    path: PathBuf::from(r"C:\Desktop\Chrome.lnk"),
                    is_dir: false,
                    ext: "lnk".into(),
                    score: 100,
                    content_snippet: None,
                },
                UnifiedHit::Filename {
                    name: "budget.docx".into(),
                    path: PathBuf::from(r"D:\Docs\budget.docx"),
                    is_dir: false,
                    ext: "docx".into(),
                    score: 90,
                    content_snippet: None,
                },
                UnifiedHit::Filename {
                    name: "cat.png".into(),
                    path: PathBuf::from(r"D:\Pics\cat.png"),
                    is_dir: false,
                    ext: "png".into(),
                    score: 80,
                    content_snippet: None,
                },
            ],
            10,
        );
        assert_eq!(list.hits.len(), 3);
        assert_eq!(list.hits[1].name(), "budget.docx");

        // User navigates to budget.docx
        list.select_index(1);
        assert_eq!(list.selected_hit().unwrap().name(), "budget.docx");

        // Stage 3: Content hits (one overlaps budget.docx, one is brand new)
        list.merge_content_hits(vec![
            UnifiedHit::Content {
                name: "budget.docx".into(),
                path: PathBuf::from(r"D:\Docs\budget.docx"),
                ext: "docx".into(),
                snippet: "年度\x01预算\x02方案".into(),
            },
            UnifiedHit::Content {
                name: "notes.md".into(),
                path: PathBuf::from(r"D:\Docs\notes.md"),
                ext: "md".into(),
                snippet: "补充\x01预算\x02记录".into(),
            },
        ]);
        assert_eq!(list.hits.len(), 4);
        assert_eq!(list.hits[1].snippet(), Some("年度\x01预算\x02方案"));
        assert_eq!(list.selected_hit().unwrap().name(), "budget.docx");

        // Stage 4: Visual hits (one duplicates cat.png, one is new)
        list.append_visual_hits(vec![
            UnifiedHit::Filename {
                name: "cat.png".into(),
                path: PathBuf::from(r"D:\Pics\cat.png"),
                is_dir: false,
                ext: "png".into(),
                score: 0,
                content_snippet: None,
            },
            UnifiedHit::Filename {
                name: "orange_cat.jpg".into(),
                path: PathBuf::from(r"D:\Pics\orange_cat.jpg"),
                is_dir: false,
                ext: "jpg".into(),
                score: 0,
                content_snippet: None,
            },
        ]);
        assert_eq!(list.hits.len(), 5);
        assert_eq!(list.hits[4].name(), "orange_cat.jpg");
        assert_eq!(list.selected_hit().unwrap().name(), "budget.docx");
    }
}
