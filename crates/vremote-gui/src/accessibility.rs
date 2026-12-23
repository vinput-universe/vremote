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

#[cfg(test)]
mod tests {
    use resvg::tiny_skia::Pixmap;
    use vremote_core::store::LocalStore;

    use super::*;
    use crate::renderer::CpuRenderer;
    use crate::service::ServiceStatus;
    use crate::svg_remote::parse_and_render_svg;

    #[test]
    fn builds_scaled_a11y_tree_and_routes_pointer_and_focus_interactions() {
        let store = LocalStore::new("/nonexistent/vremote-data", "/nonexistent/vremote-cfg");
        let mut state = GuiState::with_store(Some(ServiceStatus::Unavailable), store);
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="200"><circle id="btn-ok" cx="50" cy="100" r="30"/></svg>"#;
        let svg_layout = parse_and_render_svg(svg);
        assert!(state.finish_layout_job("remote.xiaomi.rc001_ms".into(), 0, svg_layout));

        let mut renderer = CpuRenderer::new();
        let Some(mut pixmap) = Pixmap::new(1680, 1160) else {
            return;
        };
        let frame = renderer.render(&mut pixmap, &state, 2.0);
        let (tree, id_map) = build_tree_update(&state, &frame);
        assert!(id_map.values().any(|c| *c == ControlId::LangToggle));
        assert!(
            id_map
                .values()
                .any(|c| *c == ControlId::RemoteButton("ok".into()))
        );
        assert_eq!(tree.focus, ROOT_NODE_ID);

        // Clicking inside the SVG canvas selects btn-ok via the unified hit resolver.
        if let Some(canvas) = frame.svg_canvas {
            let cx = canvas.x + canvas.w * 0.5;
            let cy = canvas.y + canvas.h * 0.5;
            let (changed, _) = state.on_pointer_click(&frame, cx, cy);
            assert!(changed);
            assert_eq!(state.selected_button, "ok");
        }

        // Focusing a control via AccessKit updates tree.focus.
        assert!(state.on_a11y_focus(ControlId::LangToggle));
        let (focused_tree, _) = build_tree_update(&state, &frame);
        assert_eq!(
            focused_tree.focus,
            node_id_for_control(&ControlId::LangToggle)
        );
    }
}
