//! Hybrid ranking with reciprocal rank fusion (RRF).

use std::collections::HashMap;

use chrono::NaiveDate;

use super::{Hit, SortOrder};

/// Standard RRF constant.
pub const RRF_K: f32 = 60.0;

/// Fuse ranked lists: score(d) = Σ 1 / (k + rank(d)). Passages from the
/// lexical list come first (they carry highlights), then semantic passages.
pub fn reciprocal_rank_fusion(lists: &[&[Hit]], sort: SortOrder, limit: usize) -> Vec<Hit> {
    let mut acc: HashMap<NaiveDate, Hit> = HashMap::new();
    for list in lists {
        for (rank, hit) in list.iter().enumerate() {
            let contribution = 1.0 / (RRF_K + rank as f32 + 1.0);
            acc.entry(hit.date)
                .and_modify(|h| {
                    h.score += contribution;
                    for p in &hit.passages {
                        if h.passages.len() < 3 {
                            h.passages.push(p.clone());
                        }
                    }
                })
                .or_insert_with(|| Hit { date: hit.date, score: contribution, passages: hit.passages.clone() });
        }
    }
    // Keep the best `limit` by fused score, then put them in the order asked for.
    let mut out: Vec<Hit> = acc.into_values().collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.date.cmp(&a.date)));
    out.truncate(limit);
    match sort {
        SortOrder::Relevance => {}
        SortOrder::Newest => out.sort_by(|a, b| b.date.cmp(&a.date)),
        SortOrder::Oldest => out.sort_by(|a, b| a.date.cmp(&b.date)),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(d: &str) -> Hit {
        Hit { date: d.parse().unwrap(), score: 0.0, passages: vec![] }
    }

    #[test]
    fn rrf_prefers_items_in_both_lists() {
        let lexical = vec![hit("2024-01-01"), hit("2024-01-02"), hit("2024-01-03")];
        let semantic = vec![hit("2024-01-03"), hit("2024-01-04"), hit("2024-01-02")];
        let fused = reciprocal_rank_fusion(&[&lexical, &semantic], SortOrder::Relevance, 10);
        let order: Vec<String> = fused.iter().map(|h| h.date.to_string()).collect();
        assert_eq!(order[0], "2024-01-03"); // ranks 3 and 1
        assert_eq!(order[1], "2024-01-02"); // ranks 2 and 3
        assert_eq!(order.len(), 4);
        assert!(fused[0].score > fused[2].score);
    }

    #[test]
    fn date_order_applies_to_the_best_matches_only() {
        let lexical = vec![hit("2024-05-01"), hit("2024-03-01"), hit("2024-01-01")];
        let semantic = vec![hit("2024-05-01"), hit("2024-03-01"), hit("2024-02-01")];
        let fused = reciprocal_rank_fusion(&[&lexical, &semantic], SortOrder::Oldest, 2);
        let order: Vec<String> = fused.iter().map(|h| h.date.to_string()).collect();
        assert_eq!(order, ["2024-03-01", "2024-05-01"], "the two best, oldest first");
    }
}
