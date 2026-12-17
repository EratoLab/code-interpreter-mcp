use std::collections::{BTreeMap, HashSet};

const MAX_TAGS: usize = 100;
const MAX_TAG_BYTES: usize = 128;
const MAX_PARAGRAPH_BYTES: usize = 2048;
const PREFIX: &str = "\n\n# Available snippet tags\n\n";

pub(super) fn paragraph<'a>(snippets: impl Iterator<Item = &'a [String]>) -> String {
    let mut counts = BTreeMap::new();
    for tags in snippets {
        let mut seen = HashSet::new();
        for raw in tags {
            let tag = raw.trim();
            if tag.is_empty() || tag.len() > MAX_TAG_BYTES || tag.chars().any(char::is_control) {
                continue;
            }
            let key = tag.to_lowercase();
            let (count, spelling) = counts.entry(key.clone()).or_insert((0usize, tag));
            *spelling = (*spelling).min(tag);
            if seen.insert(key) {
                *count += 1;
            }
        }
    }

    let mut ranked: Vec<_> = counts.into_values().collect();
    // Stable sort preserves normalized name order from the map for ties.
    ranked.sort_by_key(|&(count, _)| std::cmp::Reverse(count));
    let mut output = PREFIX.to_owned();
    let mut shown = 0;
    for &(_, tag) in ranked.iter().take(MAX_TAGS) {
        let separator = if shown == 0 { "" } else { ", " };
        let remaining = ranked.len() - shown - 1;
        let suffix_len = if remaining == 0 {
            0
        } else {
            format!(", +{remaining} more").len()
        };
        if output.len() + separator.len() + tag.len() + suffix_len + 1 > MAX_PARAGRAPH_BYTES {
            break;
        }
        output.push_str(separator);
        output.push_str(tag);
        shown += 1;
    }
    if shown == 0 {
        return String::new();
    }
    if shown < ranked.len() {
        output.push_str(&format!(", +{} more", ranked.len() - shown));
    }
    output.push('.');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_distinct_snippets_and_uses_stable_spelling() {
        let a = [" x ", "X", "x", "pdf", "apple", "Zebra"].map(String::from);
        let b = ["PDF", "provider_a", "  ", "a\nb"].map(String::from);
        let expected = format!("{PREFIX}PDF, apple, provider_a, X, Zebra.");
        assert_eq!(paragraph([&a[..], &b[..]].into_iter()), expected);
        assert_eq!(paragraph([&b[..], &a[..]].into_iter()), expected);
        let invalid = ["🦀".repeat(33), "a\0b".into(), " ".into()];
        assert_eq!(paragraph(std::iter::once(&invalid[..])), "");
    }

    #[test]
    fn count_limit_includes_only_eligible_tags() {
        for n in [99, 100, 101] {
            let mut tags: Vec<_> = (0..n).map(|i| format!("t{i:03}")).collect();
            let expected = tags[..n.min(100)].join(", ");
            tags.extend(["t000".into(), "x".repeat(129)]);
            let suffix = if n > 100 { ", +1 more" } else { "" };
            assert_eq!(
                paragraph(std::iter::once(tags.as_slice())),
                format!("{PREFIX}{expected}{suffix}.")
            );
        }
    }

    #[test]
    fn byte_limit_reserves_exact_suffix_and_keeps_unicode_whole() {
        for omitted in [0, 9, 10] {
            let mut tags: Vec<_> = (0..15)
                .map(|i| format!("{i:02}{}", "界".repeat(42)))
                .collect();
            let suffix = if omitted == 0 {
                String::new()
            } else {
                format!(", +{omitted} more")
            };
            let room = 2048 - PREFIX.len() - tags.join(", ").len() - 2 - suffix.len() - 1;
            tags.push("a".repeat(room));
            let expected = format!("{PREFIX}{}{suffix}.", tags.join(", "));
            tags.extend((0..omitted).map(|i| format!("z{i}{}", "界".repeat(42))));
            assert_eq!(expected.len(), 2048);
            assert_eq!(paragraph(std::iter::once(tags.as_slice())), expected);
            tags[15].push('界');
            assert_eq!(
                paragraph(std::iter::once(tags.as_slice())),
                format!("{PREFIX}{}, +{} more.", tags[..15].join(", "), omitted + 1)
            );
        }
    }
}
