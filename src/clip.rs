//! Facade re-exporting Chinese-CLIP plugin runtime from `crate::plugins::chinese_clip`.
pub use crate::plugins::chinese_clip::{ready, Service};

#[cfg(test)]
mod tests {
    use crate::plugins::chinese_clip::visual_hits;

    #[test]
    fn visual_matches_preserve_selection_and_skip_duplicates() {
        let mut results = crate::engine::result_merger::ResultListState::default();
        results.set_filename_hits(visual_hits(vec![
            ("a.png".into(), 0.52),
            ("b.png".into(), 0.51),
        ]));
        results.select_index(1);
        results.append_visual_hits(visual_hits(vec![
            ("b.png".into(), 0.45),
            ("c.png".into(), 0.44),
            ("d.jpg".into(), 0.20),
        ]));
        assert_eq!(results.hits.len(), 3);
        assert_eq!(results.selected_hit().unwrap().name(), "b.png");
        assert_eq!(results.hits[2].name(), "c.png");
        assert!(visual_hits(vec![("weak.png".into(), 0.1)]).is_empty());
    }
}
