//! AccessKit accessibility tree builder and stable `NodeId` mapping.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use accesskit::{Action as AkAction, Node, NodeId, Rect, Role, Toggled, Tree, TreeId, TreeUpdate};

use crate::renderer::{ControlRole, FrameLayout};
use crate::state::{ControlId, GuiState};

const ROOT_NODE_ID: NodeId = NodeId(1);

/// Deterministic `NodeId` derived from `ControlId` (never `0` or `1`).
pub fn node_id_for_control(id: &ControlId) -> NodeId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    let raw = hasher.finish();
    // Reserve 0 and 1 for null/root.
    NodeId(raw.max(2))
}

/// Build an AccessKit `TreeUpdate` and a reverse map from `NodeId` to `ControlId`.
pub fn build_tree_update(
    state: &GuiState,
    layout: &FrameLayout,
) -> (TreeUpdate, HashMap<NodeId, ControlId>) {
    let mut nodes = Vec::with_capacity(layout.controls.len() + 1);
    let mut child_ids = Vec::with_capacity(layout.controls.len());
    let mut id_map = HashMap::with_capacity(layout.controls.len());
    let scale = f64::from(layout.scale);

    for hit in &layout.controls {
        let node_id = node_id_for_control(&hit.id);
        // Guard against any accidental duplicate in a single frame.
        if id_map.contains_key(&node_id) {
            continue;
        }
        id_map.insert(node_id, hit.id.clone());
        child_ids.push(node_id);

        let role = match hit.role {
            ControlRole::Button => Role::Button,
            ControlRole::Switch => Role::Switch,
            ControlRole::Tab => Role::Tab,
            ControlRole::TextInput => Role::TextInput,
            ControlRole::ListItem => Role::ListItem,
        };
        let mut node = Node::new(role);
        node.set_label(hit.label.clone());
        node.set_bounds(Rect {
            x0: f64::from(hit.rect.x) * scale,
            y0: f64::from(hit.rect.y) * scale,
            x1: f64::from(hit.rect.x + hit.rect.w) * scale,
            y1: f64::from(hit.rect.y + hit.rect.h) * scale,
        });
        if let Some(toggled) = hit.toggled {
            node.set_toggled(if toggled {
                Toggled::True
            } else {
                Toggled::False
            });
        }
        if let Some(val) = &hit.value {
            node.set_value(val.clone());
        }
        if hit.disabled {
            node.set_disabled();
        } else {
            node.add_action(AkAction::Click);
            node.add_action(AkAction::Focus);
        }
        nodes.push((node_id, node));
    }

    let mut root = Node::new(Role::Window);
    root.set_label(state.i18n.t("app.title").to_owned());
    root.set_bounds(Rect {
        x0: 0.0,
        y0: 0.0,
        x1: f64::from(layout.width) * scale,
        y1: f64::from(layout.height) * scale,
    });
    root.set_children(child_ids);
    nodes.push((ROOT_NODE_ID, root));

    let focus = state
        .focused_control
        .as_ref()
        .map(node_id_for_control)
        .filter(|id| id_map.contains_key(id))
        .unwrap_or(ROOT_NODE_ID);

    let update = TreeUpdate {
        nodes,
        tree: Some(Tree::new(ROOT_NODE_ID)),
        tree_id: TreeId::ROOT,
        focus,
    };
    (update, id_map)
}
