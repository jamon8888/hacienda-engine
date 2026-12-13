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
/// `config.overlap_threshold`; the winner is chosen by `config.priority`. Uncovered
/// portions of either span remain in the result so choosing a winner cannot expose text.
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
        if let Some(last) = merged.last() {
            let last_end = last.end;
            let same_detection = overlap_ratio(last, &entity) > config.overlap_threshold;
            let replace = same_detection && should_replace(last, &entity, config);
            if same_detection {
                let last = merged.pop().expect("last span was just checked");
                if replace {
                    if last.start < entity.start {
                        merged.push(subspan(&last, last.start, entity.start));
                    }
                    let candidate_end = entity.end;
                    merged.push(entity);
                    if candidate_end < last.end {
                        merged.push(subspan(&last, candidate_end, last.end));
                    }
                } else {
                    let candidate_end = entity.end;
                    merged.push(last.clone());
                    if candidate_end > last.end {
                        merged.push(subspan(&entity, last.end, candidate_end));
                    }
                }
                continue;
            }

            // A partial overlap below the threshold still needs disjoint spans for
            // RedactionEngine. Keep the later span's uncovered tail.
            if entity.start < last_end && entity.end > last_end {
                merged.push(subspan(&entity, last_end, entity.end));
                continue;
            }
            if entity.start < last_end {
                continue;
            }
        }
        merged.push(entity);
    }
    merged
}

fn subspan(entity: &MergedEntity, start: u32, end: u32) -> MergedEntity {
    let text_start = (start - entity.start) as usize;
    let text_end = (end - entity.start) as usize;
    MergedEntity {
        text: entity
            .text
            .get(text_start..text_end)
            .unwrap_or_default()
            .to_owned(),
        start,
        end,
        ..entity.clone()
    }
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
    fn should_clip_partial_overlaps_to_the_earlier_span_end() {
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 0, 10)],
            vec![model_entity(PiiCategory::Person, 8, 40, 0.9)],
            &MergeConfig::default(),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 10);
        assert_eq!(merged[1].start, 10);
        assert_eq!(merged[1].end, 40);
    }

    #[test]
    fn should_keep_the_phone_tail_beyond_a_merged_model_span() {
        // A model span that partially overlaps a longer regex detection at or
        // below the configured threshold must not leave the regex tail
        // unredacted: the clipped remainder keeps full coverage.
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::PhoneNumber, 6, 17)],
            vec![model_entity(PiiCategory::Person, 0, 11, 0.9)],
            &MergeConfig::default(),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 11);
        assert_eq!(merged[1].start, 11);
        assert_eq!(merged[1].end, 17);
        assert_eq!(merged[1].category, PiiCategory::PhoneNumber);
        for pair in merged.windows(2) {
            assert!(pair[0].end <= pair[1].start, "spans overlap: {pair:?}");
        }
    }

    #[test]
    fn should_preserve_uncovered_model_text_when_regex_wins_a_nested_overlap() {
        let model_text = "0123456789abcdefghij";
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::PhoneNumber, 4, 16)],
            vec![ModelEntity {
                category: PiiCategory::Person,
                text: model_text.to_owned(),
                start: 0,
                end: 20,
                confidence: 0.9,
            }],
            &MergeConfig::default(),
        );

        assert_eq!(
            merged
                .iter()
                .map(|entity| (entity.start, entity.end))
                .collect::<Vec<_>>(),
            vec![(0, 4), (4, 16), (16, 20)]
        );
        assert_eq!(merged[0].text, "0123");
        assert_eq!(merged[1].source, EntitySource::Regex);
        assert_eq!(merged[2].text, "ghij");
    }

    #[test]
    fn should_preserve_uncovered_model_tail_when_regex_remains_the_winner() {
        let model_text = "abcdefghijklmnopqrstuvwxy";
        let config = MergeConfig {
            overlap_threshold: 0.4,
            ..Default::default()
        };
        let merged = merge_entities(
            vec![regex_entity(PiiCategory::Email, 0, 20)],
            vec![ModelEntity {
                category: PiiCategory::Person,
                text: model_text.to_owned(),
                start: 5,
                end: 30,
                confidence: 0.9,
            }],
            &config,
        );

        assert_eq!(
            merged
                .iter()
                .map(|entity| (entity.start, entity.end))
                .collect::<Vec<_>>(),
            vec![(0, 20), (20, 30)]
        );
        assert_eq!(merged[1].text, "pqrstuvwxy");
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
