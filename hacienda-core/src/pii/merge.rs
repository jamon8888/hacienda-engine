//! Merges deterministic (regex) and statistical (model) detections into one span list.

use super::types::{
    EntitySource, MergeConfig, MergePriority, ModelEntity, PiiCategory, RegexEntity,
};
use serde::{Deserialize, Serialize};

/// A detection after regex and model results have been reconciled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergedEntity {
    pub category: PiiCategory,
    /// Mention text. Empty for regex detections, which carry offsets only.
    pub text: String,
    pub start: u32,
    pub end: u32,
    pub confidence: f32,
    pub source: EntitySource,
    pub format_preserving: bool,
    pub redact_template: String,
}

/// Reconcile regex and model detections into a single non-overlapping, offset-ordered list.
///
/// Two spans are treated as the same detection when their overlap ratio exceeds
/// `config.overlap_threshold`; the winner is chosen by `config.priority`.
pub fn merge_entities(
    regex_entities: Vec<RegexEntity>,
    model_entities: Vec<ModelEntity>,
    config: &MergeConfig,
) -> Vec<MergedEntity> {
    let mut all = Vec::with_capacity(regex_entities.len() + model_entities.len());

    for e in regex_entities {
        all.push(MergedEntity {
            category: e.category,
            text: String::new(),
            start: e.start,
            end: e.end,
            confidence: e.confidence,
            source: EntitySource::Regex,
            format_preserving: e.format_preserving,
            redact_template: e.redact_template,
        });
    }

    for e in model_entities {
        let redact_template = format!("[{:?}]", e.category).to_uppercase();
        all.push(MergedEntity {
            category: e.category,
            text: e.text,
            start: e.start,
            end: e.end,
            confidence: e.confidence,
            source: EntitySource::Model,
            format_preserving: false,
            redact_template,
        });
    }

    all.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));

    let mut merged: Vec<MergedEntity> = Vec::with_capacity(all.len());
    for entity in all {
        if let Some(last) = merged.last_mut() {
            if last.source == EntitySource::Model
                && entity.source == EntitySource::Model
                && last.category == entity.category
                && entity.start < last.end
            {
                if let Some(combined) = merge_model_overlap(last, &entity) {
                    *last = combined;
                    continue;
                }
            }
        }
        match merged.last() {
            Some(last) if overlap_ratio(last, &entity) > config.overlap_threshold => {
                if should_replace(last, &entity, config) {
                    merged.pop();
                    merged.push(entity);
                }
            }
            // A partial overlap below the threshold is still a real overlap. Redaction
            // rewrites the text by slicing between spans, so keeping both would produce
            // a reversed range. Drop the later span.
            Some(last) if entity.start < last.end => {}
            _ => merged.push(entity),
        }
    }
    merged
}

fn merge_model_overlap(existing: &MergedEntity, candidate: &MergedEntity) -> Option<MergedEntity> {
    let (start, end) = (
        existing.start.min(candidate.start),
        existing.end.max(candidate.end),
    );
    let overlap_start = existing.start.max(candidate.start);
    let overlap_end = existing.end.min(candidate.end);
    let existing_overlap = existing
        .text
        .get((overlap_start - existing.start) as usize..(overlap_end - existing.start) as usize)?;
    let candidate_overlap = candidate.text.get(
        (overlap_start - candidate.start) as usize..(overlap_end - candidate.start) as usize,
    )?;
    if existing_overlap != candidate_overlap {
        return None;
    }
    let text = if existing.start <= candidate.start {
        format!(
            "{}{}",
            existing.text,
            &candidate.text[(overlap_end - candidate.start) as usize..]
        )
    } else {
        format!(
            "{}{}",
            candidate.text,
            &existing.text[(overlap_end - existing.start) as usize..]
        )
    };
    let mut merged = if candidate.confidence > existing.confidence {
        candidate.clone()
    } else {
        existing.clone()
    };
    merged.start = start;
    merged.end = end;
    merged.text = text;
    Some(merged)
}

fn overlap_ratio(a: &MergedEntity, b: &MergedEntity) -> f32 {
    let inter_start = a.start.max(b.start);
    let inter_end = a.end.min(b.end);
    if inter_start >= inter_end {
        return 0.0;
    }
    let inter = (inter_end - inter_start) as f32;
    let union = (a.end - a.start).max(b.end - b.start) as f32;
    inter / union
}

fn should_replace(existing: &MergedEntity, candidate: &MergedEntity, config: &MergeConfig) -> bool {
    match config.priority {
        MergePriority::RegexFirst => match (existing.source, candidate.source) {
            (EntitySource::Regex, EntitySource::Model) => false,
            (EntitySource::Model, EntitySource::Regex) => true,
            _ => prefer_stronger(existing, candidate, config),
        },
        MergePriority::HigherConfidence => {
            candidate.confidence - existing.confidence > config.confidence_epsilon
        }
        MergePriority::LongerSpan => {
            (candidate.end - candidate.start) > (existing.end - existing.start)
        }
    }
}

fn prefer_stronger(
    existing: &MergedEntity,
    candidate: &MergedEntity,
    config: &MergeConfig,
) -> bool {
    if candidate.confidence - existing.confidence > config.confidence_epsilon {
        return true;
    }
    (candidate.end - candidate.start) > (existing.end - existing.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regex_entity(category: PiiCategory, start: u32, end: u32) -> RegexEntity {
        RegexEntity::new(category, start, end)
    }

    fn model_entity(category: PiiCategory, start: u32, end: u32, confidence: f32) -> ModelEntity {
        ModelEntity {
            category,
            text: "x".into(),
            start,
            end,
            confidence,
        }
    }

    #[test]
    fn should_keep_disjoint_spans_from_both_sources() {
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 0, 10)],
            vec![model_entity(PiiCategory::Person, 20, 30, 0.9)],
            &MergeConfig::default(),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].source, EntitySource::Regex);
        assert_eq!(merged[1].source, EntitySource::Model);
    }

    #[test]
    fn should_prefer_regex_over_model_when_spans_overlap() {
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 0, 10)],
            vec![model_entity(PiiCategory::Person, 0, 10, 0.99)],
            &MergeConfig::default(),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, EntitySource::Regex);
        assert_eq!(merged[0].category, PiiCategory::Email);
    }

    #[test]
    fn should_drop_partial_overlaps_below_the_threshold() {
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 0, 10)],
            vec![model_entity(PiiCategory::Person, 8, 40, 0.9)],
            &MergeConfig::default(),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].end, 10);
    }

    #[test]
    fn should_return_spans_in_offset_order() {
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 30, 40)],
            vec![model_entity(PiiCategory::Person, 0, 10, 0.9)],
            &MergeConfig::default(),
        );
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[1].start, 30);
    }

    #[test]
    fn should_never_emit_overlapping_spans() {
        let merged = merge_entities(
            vec![
                regex_entity(PiiCategory::Email, 0, 10),
                regex_entity(PiiCategory::Iban, 5, 25),
            ],
            vec![
                model_entity(PiiCategory::Person, 3, 12, 0.9),
                model_entity(PiiCategory::Address, 24, 60, 0.7),
            ],
            &MergeConfig::default(),
        );
        for pair in merged.windows(2) {
            assert!(pair[0].end <= pair[1].start, "spans overlap: {pair:?}");
        }
    }

    #[test]
    fn should_union_overlapping_model_spans_for_the_same_entity() {
        let mut short = model_entity(PiiCategory::Person, 0, 5, 0.99);
        short.text = "Alice".into();
        let mut full = model_entity(PiiCategory::Person, 0, 11, 0.7);
        full.text = "Alice Smith".into();

        let merged = merge_entities(vec![], vec![short, full], &MergeConfig::default());

        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].start, merged[0].end), (0, 11));
        assert_eq!(merged[0].text, "Alice Smith");
    }

    #[test]
    fn should_take_the_more_confident_model_span_under_higher_confidence_priority() {
        let config = MergeConfig {
            priority: MergePriority::HigherConfidence,
            ..Default::default()
        };
        let merged = merge_entities(
            vec![],
            vec![
                model_entity(PiiCategory::Person, 0, 10, 0.4),
                model_entity(PiiCategory::FullName, 0, 10, 0.95),
            ],
            &config,
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].category, PiiCategory::FullName);
    }
}
