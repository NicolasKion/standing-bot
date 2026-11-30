//! The zKillBot advanced filter that matches the killmails of the network.

use std::collections::BTreeSet;
use std::ops::Range;

use crate::access::Affiliation;
use crate::store::{BlueContact, BlueKind};

/// Ids of NPC corporations. Anyone can be in one, so they are not watched.
const NPC_CORPORATIONS: Range<i64> = 1_000_000..2_000_000;

/// zKillBot repeats the filter in its answer, which Discord caps at 2000
/// characters, and the bot's own answer needs room around it too.
pub const FILTER_LIMIT: usize = 1800;

/// One rule per corporation of the network and per blue contact, joined with
/// zKillBot's "or". A corporation in a blue alliance is covered by the
/// alliance's rule. `None` when there is nothing to watch.
pub fn filter(affiliations: &[Affiliation], blues: &[BlueContact]) -> Option<String> {
    let of_kind = |kind: BlueKind| {
        blues
            .iter()
            .filter(move |blue| blue.kind == kind)
            .map(|blue| blue.contact_id)
    };
    let alliances: BTreeSet<i64> = of_kind(BlueKind::Alliance).collect();
    let corporations: BTreeSet<i64> = affiliations
        .iter()
        .filter(|who| !who.alliance_id.is_some_and(|id| alliances.contains(&id)))
        .map(|who| who.corporation_id)
        .filter(|id| !NPC_CORPORATIONS.contains(id))
        .chain(of_kind(BlueKind::Corporation))
        .collect();

    let rules: Vec<String> = alliances
        .iter()
        .map(|id| format!("alliance_id={id}"))
        .chain(corporations.iter().map(|id| format!("corporation_id={id}")))
        .collect();
    (!rules.is_empty()).then(|| rules.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pilot(corporation_id: i64, alliance_id: Option<i64>) -> Affiliation {
        Affiliation {
            character_id: 1,
            corporation_id,
            alliance_id,
        }
    }

    fn blue(contact_id: i64, kind: BlueKind) -> BlueContact {
        BlueContact {
            contact_id,
            name: "Friends".to_owned(),
            kind,
        }
    }

    #[test]
    fn corporations_are_listed_once_in_order() {
        let pilots = [pilot(98_000_002, None), pilot(98_000_001, Some(99_000_001))];
        let twice = [pilots[0], pilots[1], pilots[0]];
        assert_eq!(
            filter(&twice, &[]).as_deref(),
            Some("corporation_id=98000001,corporation_id=98000002")
        );
    }

    #[test]
    fn npc_corporations_are_left_out() {
        assert_eq!(filter(&[pilot(1_000_169, None)], &[]), None);
    }

    #[test]
    fn blue_alliance_covers_its_corporations() {
        let pilots = [pilot(98_000_001, Some(99_000_001)), pilot(98_000_002, None)];
        let blues = [blue(99_000_001, BlueKind::Alliance)];
        assert_eq!(
            filter(&pilots, &blues).as_deref(),
            Some("alliance_id=99000001,corporation_id=98000002")
        );
    }

    #[test]
    fn blue_corporation_is_watched_without_a_member() {
        let blues = [blue(98_000_009, BlueKind::Corporation)];
        assert_eq!(
            filter(&[], &blues).as_deref(),
            Some("corporation_id=98000009")
        );
    }
}
