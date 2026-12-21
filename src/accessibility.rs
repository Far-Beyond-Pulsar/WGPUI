#![allow(missing_docs)]
/// Semantic role for an interactive or structural UI element.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Role {
    #[default] None,
    Button, Checkbox, Combobox, Dialog, Grid, GridCell, Heading, Image,
    Link, List, ListBox, ListItem, Menu, MenuItem, ProgressBar, Radio,
    RadioGroup, ScrollBar, SearchBox, Slider, SpinButton, Tab, TabList,
    TextBox, Tree, TreeItem, Log,
}

/// Small compatibility facade for gpui-base's accesskit integration. The
/// renderer currently owns accessibility publication; these values preserve
/// the upstream component API while remaining harmless on unsupported hosts.
pub mod accesskit {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Role { GenericContainer, RadioGroup, ToggleButton }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Toggled { True, False, Mixed }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Orientation { Horizontal, Vertical }
    /// Accessibility node metadata collected by elements before publication.
    ///
    /// The platform backends can translate this compact representation to
    /// their native accessibility tree. Keeping the values here (instead of
    /// discarding them) also makes custom elements useful on backends that
    /// are initialized after the element has been laid out.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Node {
        role: Option<Role>,
        label: Option<String>,
        read_only: bool,
        toggled: Option<Toggled>,
        orientation: Option<Orientation>,
    }
    impl Node {
        pub fn set_role(&mut self, role: Role) { self.role = Some(role); }
        pub fn set_label(&mut self, label: &str) { self.label = Some(label.to_owned()); }
        pub fn set_read_only(&mut self) { self.read_only = true; }
        pub fn set_toggled(&mut self, toggled: Toggled) { self.toggled = Some(toggled); }
        pub fn set_orientation(&mut self, orientation: Orientation) { self.orientation = Some(orientation); }
        pub fn role(&self) -> Option<Role> { self.role }
        pub fn label(&self) -> Option<&str> { self.label.as_deref() }
        pub fn is_read_only(&self) -> bool { self.read_only }
        pub fn toggled(&self) -> Option<Toggled> { self.toggled }
        pub fn orientation(&self) -> Option<Orientation> { self.orientation }
    }
}

use crate::{App, Bounds, ClickEvent, FocusHandle, FocusId, GlobalElementId, Pixels, Window};
use native_accesskit::{Action, Node, NodeId, Tree, TreeUpdate};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) enum AccessibilityRequest {
    InitialTree,
    Action(native_accesskit::ActionRequest),
}

const ROOT: NodeId = NodeId(0);

pub(crate) fn next_control_id() -> NodeId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NodeId(NEXT.fetch_add(1, Ordering::Relaxed))
}

#[derive(Clone)]
pub(crate) struct AccessibleControl {
    pub(crate) id: NodeId,
    pub(crate) role: Role,
    pub(crate) element: GlobalElementId,
    pub(crate) metadata: accesskit::Node,
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) focus: Option<FocusHandle>,
    pub(crate) listeners: Vec<crate::ClickListener>,
}

impl AccessibleControl {
    pub(crate) fn perform(&self, action: Action, window: &mut Window, cx: &mut App) {
        match action {
            Action::Focus => {
                if let Some(handle) = &self.focus {
                    handle.focus(window, cx);
                }
            }
            Action::Click => {
                let event = ClickEvent::Accessibility(self.bounds);
                for listener in &self.listeners {
                    listener(&event, window, cx);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn control_tree(
    controls: &[AccessibleControl],
    focused: Option<FocusId>,
    scale: f32,
) -> TreeUpdate {
    let mut root = Node::new(native_accesskit::Role::Window);
    let mut nodes: Vec<(NodeId, Node)> = Vec::with_capacity(controls.len() + 1);
    let mut focus = ROOT;
    let mut parents: Vec<(&[crate::ElementId], usize)> = Vec::new();
    for control in controls {
        let mut node = Node::new(control.role.into());
        if let Some(label) = control.metadata.label() {
            node.set_label(label);
        }
        if let Some(role) = control.metadata.role() {
            node.set_role(match role {
                accesskit::Role::GenericContainer => native_accesskit::Role::GenericContainer,
                accesskit::Role::ToggleButton => native_accesskit::Role::Button,
                accesskit::Role::RadioGroup => native_accesskit::Role::RadioGroup,
            });
        }
        // AccessKit does not infer a live region from the log role.
        if node.role() == native_accesskit::Role::Log {
            node.set_live(native_accesskit::Live::Polite);
        }
        if control.metadata.is_read_only() {
            node.set_read_only();
        }
        if let Some(value) = control.metadata.toggled() {
            node.set_toggled(match value {
                accesskit::Toggled::True => native_accesskit::Toggled::True,
                accesskit::Toggled::False => native_accesskit::Toggled::False,
                accesskit::Toggled::Mixed => native_accesskit::Toggled::Mixed,
            });
        }
        if let Some(value) = control.metadata.orientation() {
            node.set_orientation(match value {
                accesskit::Orientation::Horizontal => native_accesskit::Orientation::Horizontal,
                accesskit::Orientation::Vertical => native_accesskit::Orientation::Vertical,
            });
        }
        let physical_coordinate = |coordinate: Pixels| f64::from(coordinate.0 * scale);
        node.set_bounds(native_accesskit::Rect::new(
            physical_coordinate(control.bounds.left()),
            physical_coordinate(control.bounds.top()),
            physical_coordinate(control.bounds.right()),
            physical_coordinate(control.bounds.bottom()),
        ));
        if !control.listeners.is_empty() {
            node.add_action(Action::Click);
        }
        if let Some(handle) = &control.focus {
            node.add_action(Action::Focus);
            if focused == Some(handle.id) {
                focus = control.id;
            }
        }
        while parents
            .last()
            .is_some_and(|(path, _)| !control.element.0.starts_with(path))
        {
            parents.pop();
        }
        if let Some((_, index)) = parents.last() {
            nodes[*index].1.push_child(control.id);
        } else {
            root.push_child(control.id);
        }
        parents.push((&control.element.0, nodes.len()));
        nodes.push((control.id, node));
    }
    nodes.push((ROOT, root));
    TreeUpdate {
        nodes,
        tree: Some(Tree::new(ROOT)),
        tree_id: native_accesskit::TreeId::ROOT,
        focus,
    }
}

impl From<Role> for native_accesskit::Role {
    fn from(role: Role) -> Self {
        match role {
            Role::None => Self::GenericContainer,
            Role::Button => Self::Button,
            Role::Checkbox => Self::CheckBox,
            Role::Combobox => Self::ComboBox,
            Role::Dialog => Self::Dialog,
            Role::Grid => Self::Grid,
            Role::GridCell => Self::Cell,
            Role::Heading => Self::Heading,
            Role::Image => Self::Image,
            Role::Link => Self::Link,
            Role::List => Self::List,
            Role::ListBox => Self::ListBox,
            Role::ListItem => Self::ListItem,
            Role::Menu => Self::Menu,
            Role::MenuItem => Self::MenuItem,
            Role::ProgressBar => Self::ProgressIndicator,
            Role::Radio => Self::RadioButton,
            Role::RadioGroup => Self::RadioGroup,
            Role::ScrollBar => Self::ScrollBar,
            Role::SearchBox => Self::SearchInput,
            Role::Slider => Self::Slider,
            Role::SpinButton => Self::SpinButton,
            Role::Tab => Self::Tab,
            Role::TabList => Self::TabList,
            Role::TextBox => Self::TextInput,
            Role::Tree => Self::Tree,
            Role::TreeItem => Self::TreeItem,
            Role::Log => Self::Log,
        }
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use crate::{
        AnyWindowHandle, Context, IntoElement, Render, TestAppContext, div, prelude::*, px, size,
    };

    #[test]
    fn log_announces_its_label_politely() {
        let mut metadata = accesskit::Node::default();
        metadata.set_label("Activation count 1");
        let log = AccessibleControl {
            id: next_control_id(),
            role: Role::Log,
            element: GlobalElementId(vec!["count".into()].into()),
            metadata,
            bounds: Bounds::default(),
            focus: None,
            listeners: Vec::new(),
        };
        let id = log.id;
        let tree = control_tree(&[log], None, 1.0);
        let (_, node) = tree
            .nodes
            .iter()
            .find(|(key, _)| *key == id)
            .expect("log node");
        assert_eq!(node.label(), Some("Activation count 1"));
        assert_eq!(node.live(), Some(native_accesskit::Live::Polite));
    }

    struct HiddenControls;

    impl Render for HiddenControls {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut invisible = div().id("invisible").role(Role::Button);
            invisible.style().visibility = Some(crate::Visibility::Hidden);
            div()
                .child(div().id("visible").role(Role::Button).aria_label("Visible"))
                .child(invisible)
                .child(div().id("hidden").role(Role::Button).hidden())
        }
    }

    #[gpui::test]
    fn only_visible_controls_are_exposed(cx: &mut TestAppContext) {
        let handle = cx.open_window(size(px(100.), px(100.)), |_, _| HiddenControls);
        cx.run_until_parked();
        handle
            .update(cx, |_, window, _| {
                let controls = &window.rendered_frame.accessible_controls;
                let tree = control_tree(controls, None, 1.0);
                let buttons: Vec<_> = tree
                    .nodes
                    .iter()
                    .filter(|(_, node)| node.role() == native_accesskit::Role::Button)
                    .map(|(_, node)| node.label())
                    .collect();
                assert_eq!(buttons, [Some("Visible")]);
            })
            .expect("test window");
    }

    struct RemovableControl(usize);

    impl Render for RemovableControl {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut container = div();
            if self.0 == 0 {
                container =
                    container.child(div().id("command").role(crate::Role::Button).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.0 += 1;
                            cx.notify();
                        }),
                    ));
            }
            container
        }
    }

    #[gpui::test]
    fn queued_click_cannot_activate_a_removed_control(cx: &mut TestAppContext) {
        let handle = cx.open_window(size(px(100.), px(100.)), |_, _| RemovableControl(0));
        cx.run_until_parked();
        let id = handle
            .update(cx, |_, window, _| {
                window.rendered_frame.accessible_controls[0].id
            })
            .unwrap();
        let window_handle: AnyWindowHandle = handle.into();
        window_handle
            .update(cx, |_, window, cx| {
                for _ in 0..2 {
                    window.dispatch_accessibility_action(
                        native_accesskit::ActionRequest {
                            action: native_accesskit::Action::Click,
                            target_tree: native_accesskit::TreeId::ROOT,
                            target_node: id,
                            data: None,
                        },
                        cx,
                    );
                    // Keep both requests in one turn, before the test platform presents a frame.
                    window.refresh();
                }
            })
            .unwrap();
        let count = handle.update(cx, |view, _, _| view.0).unwrap();
        assert_eq!(count, 1);
    }
}
