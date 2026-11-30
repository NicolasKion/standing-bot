//! The zKillBot advanced filter that matches the killmails of the network.

/// Discord takes at most this many characters in one slash command option.
pub const FILTER_LIMIT: usize = 6000;

/// One rule per character, joined with zKillBot's "or". `None` when there is
/// no character to watch.
pub fn filter(character_ids: &[i64]) -> Option<String> {
    let mut ids = character_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let rules: Vec<String> = ids.iter().map(|id| format!("character_id={id}")).collect();
    (!rules.is_empty()).then(|| rules.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_are_listed_once_in_order() {
        assert_eq!(
            filter(&[95_000_002, 95_000_001, 95_000_002]).as_deref(),
            Some("character_id=95000001,character_id=95000002")
        );
    }

    #[test]
    fn empty_network_has_no_filter() {
        assert_eq!(filter(&[]), None);
    }
}
