use engine::Status;

/// Which neighbour to pick when cycling a task's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Next,
    Prev,
}

/// Returns the status adjacent to `current` on the ring "none, then every
/// status in display order" (`statuses` is already in display order),
/// wrapping around at both ends. `Some(None)` means "no status".
/// Returns None when `current` names a status not in the list: the view is
/// then stale relative to the database, and writing a status picked from
/// an inconsistent view could change data the user never asked to touch.
pub fn adjacent_status_id(
    statuses: &[Status],
    current: Option<i64>,
    direction: Direction,
) -> Option<Option<i64>> {
    let ring: Vec<Option<i64>> = std::iter::once(None)
        .chain(statuses.iter().map(|status| Some(status.id)))
        .collect();
    let position = ring.iter().position(|&id| id == current)?;
    let adjacent = match direction {
        Direction::Next => (position + 1) % ring.len(),
        Direction::Prev => (position + ring.len() - 1) % ring.len(),
    };
    Some(ring[adjacent])
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::StatusKind;

    fn status(id: i64, display_order: i64) -> Status {
        Status {
            id,
            label: format!("status {id}"),
            kind: StatusKind::Open,
            color: "white".to_string(),
            key: ' ',
            display_order,
            is_default: false,
        }
    }

    fn fixture() -> Vec<Status> {
        vec![status(10, 0), status(20, 1), status(30, 2)]
    }

    // Tests stepping to the next status from a middle position.
    // Given: statuses [10, 20, 30] in display order with current 20
    // When: asking for the next status
    // Then: 30 (the following one) is returned
    #[test]
    fn next_from_middle_returns_following_status() {
        assert_eq!(
            adjacent_status_id(&fixture(), Some(20), Direction::Next),
            Some(Some(30))
        );
    }

    // Tests forward wrap-around at the end of the list, which passes
    // through "none" before the first status.
    // Given: statuses [10, 20, 30] with current 30 (the last)
    // When: asking for the next status
    // Then: "none" is returned
    #[test]
    fn next_from_last_wraps_to_none() {
        assert_eq!(
            adjacent_status_id(&fixture(), Some(30), Direction::Next),
            Some(None)
        );
    }

    // Tests leaving "none" forwards.
    // Given: statuses [10, 20, 30] and a task with no status
    // When: asking for the next status
    // Then: 10 (the first) is returned
    #[test]
    fn next_from_none_returns_first_status() {
        assert_eq!(
            adjacent_status_id(&fixture(), None, Direction::Next),
            Some(Some(10))
        );
    }

    // Tests leaving "none" backwards.
    // Given: statuses [10, 20, 30] and a task with no status
    // When: asking for the previous status
    // Then: 30 (the last) is returned
    #[test]
    fn prev_from_none_returns_last_status() {
        assert_eq!(
            adjacent_status_id(&fixture(), None, Direction::Prev),
            Some(Some(30))
        );
    }

    // Tests stepping to the previous status from a middle position.
    // Given: statuses [10, 20, 30] with current 20
    // When: asking for the previous status
    // Then: 10 (the preceding one) is returned
    #[test]
    fn prev_from_middle_returns_preceding_status() {
        assert_eq!(
            adjacent_status_id(&fixture(), Some(20), Direction::Prev),
            Some(Some(10))
        );
    }

    // Tests stepping back from the first status, which lands on "none".
    // Given: statuses [10, 20, 30] with current 10 (the first)
    // When: asking for the previous status
    // Then: "none" is returned
    #[test]
    fn prev_from_first_returns_none() {
        assert_eq!(
            adjacent_status_id(&fixture(), Some(10), Direction::Prev),
            Some(None)
        );
    }

    // Tests the defensive path for a current id missing from the list.
    // Given: statuses [10, 20, 30] and a current id 99 that none of them has
    // When: asking for the next status
    // Then: None is returned so the caller performs no write from a view
    //       that is out of sync with the database
    #[test]
    fn unknown_current_id_yields_none() {
        assert_eq!(
            adjacent_status_id(&fixture(), Some(99), Direction::Next),
            None
        );
    }

    // Tests cycling with a single status: the ring is "none" and it.
    // Given: a single status 10
    // When: asking for the next and the previous status from 10
    // Then: both return "none"
    #[test]
    fn single_status_alternates_with_none() {
        let statuses = vec![status(10, 0)];

        assert_eq!(
            adjacent_status_id(&statuses, Some(10), Direction::Next),
            Some(None)
        );
        assert_eq!(
            adjacent_status_id(&statuses, Some(10), Direction::Prev),
            Some(None)
        );
    }
}
