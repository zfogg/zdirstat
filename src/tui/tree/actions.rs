use crate::snapshot::{EntryId, Snapshot};

use super::{Expansion, TreeAction, TreeMotion, TreeQuery, TreeState};
use crate::tui::{Direction, input::Action, panels::CleanupMode};

/// Map actions resolved by the shared input registry to widget actions.
/// Hosts handle pane focus and search editing before calling this adapter.
pub fn from_action(action: Action, state: &TreeState) -> Option<TreeAction> {
    from_action_with_sort(action, state.sort())
}

/// Resolve registry actions without consulting the map projection.
pub fn from_remote_action(action: Action, state: &super::remote::RemoteTree) -> Option<TreeAction> {
    from_action_with_sort(action, state.sort())
}

fn from_action_with_sort(action: Action, sort: super::TreeSort) -> Option<TreeAction> {
    let motion = match action {
        Action::Move(Direction::Up) => TreeMotion::Up,
        Action::Move(Direction::Down) => TreeMotion::Down,
        Action::Move(Direction::Left) => TreeMotion::Left,
        Action::Move(Direction::Right) => TreeMotion::Right,
        Action::Parent => TreeMotion::Parent,
        Action::First => TreeMotion::First,
        Action::Last => TreeMotion::Last,
        Action::PageUp => TreeMotion::PageUp,
        Action::PageDown => TreeMotion::PageDown,
        Action::NextMatch => TreeMotion::NextMatch,
        Action::PreviousMatch => TreeMotion::PreviousMatch,
        Action::Activate => return Some(TreeAction::SetExpanded(Expansion::Toggle)),
        Action::ExpandTree => return Some(TreeAction::SetExpanded(Expansion::ExpandRecursively)),
        Action::CollapseTree => {
            return Some(TreeAction::SetExpanded(Expansion::CollapseRecursively));
        }
        Action::SortPane => return Some(TreeAction::SetSort(sort.next())),
        Action::ClearQuery => return Some(TreeAction::SetQuery(TreeQuery::default())),
        Action::ToggleMark => return Some(TreeAction::ToggleMark),
        Action::ReviewCleanup => return Some(TreeAction::ReviewCleanup(CleanupMode::Trash)),
        Action::PermanentlyDeleteSelection => {
            return Some(TreeAction::ReviewCleanup(CleanupMode::Permanent));
        }
        _ => return None,
    };
    Some(TreeAction::Move(motion))
}

/// A tree row can highlight the map when its own tile or an aggregate
/// containing it is present. Hosts keep the original row identity.
pub fn represented_by(snapshot: &Snapshot, entry: EntryId, tile: &crate::map::Tile) -> bool {
    use crate::map::TileId;
    match tile.id {
        TileId::Entry(id) => id == entry,
        TileId::Group(group) => {
            let mut current = Some(entry);
            while let Some(id) = current.filter(|&id| id != group.parent) {
                if tile.members.contains(&id) {
                    return true;
                }
                current = snapshot.entry(id).and_then(|entry| entry.parent);
            }
            false
        }
    }
}
