#![allow(missing_docs)]
/// Semantic role for an interactive or structural UI element.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Role {
    #[default] None,
    Button, Checkbox, Combobox, Dialog, Grid, GridCell, Heading, Image,
    Link, List, ListBox, ListItem, Menu, MenuItem, ProgressBar, Radio,
    RadioGroup, ScrollBar, SearchBox, Slider, SpinButton, Tab, TabList,
    TextBox, Tree, TreeItem, Log, Group, Label, Status, Alert,
}

/// Small compatibility facade for gpui-base's accesskit integration. The
/// renderer currently owns accessibility publication; these values preserve
/// the upstream component API while remaining harmless on unsupported hosts.
pub mod accesskit {
    pub use native_accesskit::ActionData;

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

use crate::{
    AccessibleAction, App, Bounds, ClickEvent, FocusHandle, FocusId, GlobalElementId, Pixels,
    Window,
};
use native_accesskit::{Action, Node, NodeId, Tree, TreeUpdate};
use std::{
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) type AccessibleActionListener =
    Rc<dyn Fn(Option<&accesskit::ActionData>, &mut Window, &mut App)>;

impl From<accesskit::Toggled> for native_accesskit::Toggled {
    fn from(value: accesskit::Toggled) -> Self {
        match value {
            accesskit::Toggled::True => Self::True,
            accesskit::Toggled::False => Self::False,
            accesskit::Toggled::Mixed => Self::Mixed,
        }
    }
}

impl From<AccessibleAction> for Action {
    fn from(value: AccessibleAction) -> Self {
        match value {
            AccessibleAction::Click => Self::Click,
            AccessibleAction::Increment => Self::Increment,
            AccessibleAction::Decrement => Self::Decrement,
            AccessibleAction::SetValue => Self::SetValue,
        }
    }
}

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
    pub(crate) properties: Option<Rc<Node>>,
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) focus: Option<FocusHandle>,
    pub(crate) listeners: Vec<crate::ClickListener>,
    pub(crate) action_listeners: Vec<(Action, AccessibleActionListener)>,
}

impl AccessibleControl {
    pub(crate) fn perform(
        &self,
        action: Action,
        data: Option<&accesskit::ActionData>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self
            .properties
            .as_ref()
            .is_some_and(|properties| properties.is_disabled())
        {
            return;
        }
        let mut handled = false;
        for (registered_action, listener) in &self.action_listeners {
            if *registered_action == action {
                listener(data, window, cx);
                handled = true;
            }
        }
        if handled {
            return;
        }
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
        let mut node = control.properties.as_deref().cloned().unwrap_or_default();
        node.set_role(control.role.into());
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
        // AccessKit does not infer a live region from these roles.
        match node.role() {
            native_accesskit::Role::Log | native_accesskit::Role::Status => {
                node.set_live(native_accesskit::Live::Polite);
            }
            native_accesskit::Role::Alert => node.set_live(native_accesskit::Live::Assertive),
            _ => {}
        }
        if control.metadata.is_read_only() {
            node.set_read_only();
        }
        if let Some(value) = control.metadata.toggled() {
            node.set_toggled(value.into());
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
        if !node.is_disabled() {
            if !control.listeners.is_empty() {
                node.add_action(Action::Click);
            }
            if control.focus.is_some() {
                node.add_action(Action::Focus);
            }
            for (action, _) in &control.action_listeners {
                node.add_action(*action);
            }
        }
        if let Some(handle) = &control.focus {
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
            Role::Group => Self::Group,
            Role::Label => Self::Label,
            Role::Status => Self::Status,
            Role::Alert => Self::Alert,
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
            properties: None,
            bounds: Bounds::default(),
            focus: None,
            listeners: Vec::new(),
            action_listeners: Vec::new(),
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

    struct Controls {
        focus: FocusHandle,
        disabled: bool,
        remove_slider: bool,
        actions: Vec<(Action, Option<accesskit::ActionData>)>,
        clicks: usize,
    }

    impl Render for Controls {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut group = div()
                .id("group")
                .role(Role::Group)
                .child(div().aria_label("Settings").id("label").role(Role::Label))
                .child(div().id("status").role(Role::Status).aria_label("Ready"))
                .child(
                    div()
                        .id("alert")
                        .role(Role::Alert)
                        .aria_label("Check input"),
                )
                .child(
                    div()
                        .aria_toggled(accesskit::Toggled::Mixed)
                        .id("checkbox")
                        .role(Role::Checkbox)
                        .aria_expanded(false)
                        .aria_selected(true),
                );
            if !self.remove_slider {
                let mut slider = div()
                    .aria_numeric_value_step(0.5)
                    .id("volume")
                    .role(Role::Slider)
                    .aria_label("Volume")
                    .aria_description("Output level")
                    .accessibility_id("output-volume")
                    .aria_value("3.5 dB")
                    .aria_numeric_value(3.5)
                    .aria_min_numeric_value(0.)
                    .aria_max_numeric_value(12.)
                    .aria_disabled(self.disabled)
                    .track_focus(&self.focus)
                    .w(px(40.))
                    .h(px(20.))
                    .on_click(cx.listener(|this, _, _, _| this.clicks += 1));
                for action in [
                    AccessibleAction::Click,
                    AccessibleAction::Increment,
                    AccessibleAction::Decrement,
                    AccessibleAction::SetValue,
                ] {
                    let entity = cx.entity();
                    slider = slider.on_a11y_action(action, move |data, _, cx| {
                        entity.update(cx, |this, _| {
                            this.actions.push((action.into(), data.cloned()))
                        });
                    });
                }
                group = group.child(slider);
            }
            group
        }
    }

    fn open_controls(cx: &mut TestAppContext) -> crate::WindowHandle<Controls> {
        let window = cx.open_window(size(px(100.), px(100.)), |_, cx| Controls {
            focus: cx.focus_handle(),
            disabled: false,
            remove_slider: false,
            actions: Vec::new(),
            clicks: 0,
        });
        cx.run_until_parked();
        window
    }

    fn rendered_tree(window: &Window) -> TreeUpdate {
        control_tree(
            &window.rendered_frame.accessible_controls,
            window.focus,
            window.scale_factor(),
        )
    }

    fn node_by_role(tree: &TreeUpdate, role: native_accesskit::Role) -> &(NodeId, Node) {
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role)
            .expect("rendered node for role")
    }

    fn request(
        window: &mut Window,
        cx: &mut App,
        target_node: NodeId,
        action: Action,
        data: Option<accesskit::ActionData>,
    ) {
        window.dispatch_accessibility_action(
            native_accesskit::ActionRequest {
                target_tree: native_accesskit::TreeId::ROOT,
                target_node,
                action,
                data,
            },
            cx,
        );
    }

    #[gpui::test]
    fn publishes_control_properties_and_live_roles(cx: &mut TestAppContext) {
        use native_accesskit::{Live, Role};

        let handle = open_controls(cx);
        handle
            .update(cx, |_, window, _| {
                let tree = rendered_tree(window);
                let (slider_id, slider) = node_by_role(&tree, Role::Slider);
                let (_, group) = node_by_role(&tree, Role::Group);
                assert!(group.children().contains(slider_id));
                assert_eq!(slider.label(), Some("Volume"));
                assert_eq!(slider.description(), Some("Output level"));
                assert_eq!(slider.author_id(), Some("output-volume"));
                assert_eq!(slider.value(), Some("3.5 dB"));
                assert_eq!(slider.numeric_value(), Some(3.5));
                assert_eq!(slider.min_numeric_value(), Some(0.));
                assert_eq!(slider.max_numeric_value(), Some(12.));
                assert_eq!(slider.numeric_value_step(), Some(0.5));
                assert!(!slider.is_disabled());
                for action in [
                    Action::Focus,
                    Action::Click,
                    Action::Increment,
                    Action::Decrement,
                    Action::SetValue,
                ] {
                    assert!(slider.supports_action(action));
                }
                let (_, checkbox) = node_by_role(&tree, Role::CheckBox);
                assert_eq!(checkbox.toggled(), Some(native_accesskit::Toggled::Mixed));
                assert_eq!(checkbox.is_expanded(), Some(false));
                assert_eq!(checkbox.is_selected(), Some(true));
                assert_eq!(node_by_role(&tree, Role::Label).1.label(), Some("Settings"));
                assert_eq!(
                    node_by_role(&tree, Role::Status).1.live(),
                    Some(Live::Polite)
                );
                assert_eq!(
                    node_by_role(&tree, Role::Alert).1.live(),
                    Some(Live::Assertive)
                );
            })
            .expect("test window");
    }

    #[gpui::test]
    fn routes_native_actions_once_and_preserves_focus_and_ordinary_clicks(cx: &mut TestAppContext) {
        let handle = open_controls(cx);
        let (slider_id, center) = handle
            .update(cx, |view, window, _| {
                assert!(view.focus.is_rendered(window));
                let control = window
                    .rendered_frame
                    .accessible_controls
                    .iter()
                    .find(|control| control.role == Role::Slider)
                    .expect("rendered slider");
                (control.id, control.bounds.center())
            })
            .expect("test window");
        let requests = [
            (Action::Click, None),
            (Action::Increment, None),
            (Action::Decrement, None),
            (
                Action::SetValue,
                Some(accesskit::ActionData::NumericValue(5.5)),
            ),
        ];
        let window_handle: AnyWindowHandle = handle.into();
        window_handle
            .update(cx, |_, window, cx| {
                request(window, cx, slider_id, Action::Focus, None);
                for (action, data) in requests.iter().cloned() {
                    request(window, cx, slider_id, action, data);
                }
            })
            .expect("test window");
        handle
            .update(cx, |view, window, _| {
                assert!(view.focus.is_focused(window));
                assert_eq!(rendered_tree(window).focus, slider_id);
                assert_eq!(view.actions, requests);
                assert_eq!(view.clicks, 0);
            })
            .expect("test window");
        let mut visual_context = crate::VisualTestContext::from_window(window_handle, cx);
        visual_context.simulate_mouse_move(center, None, crate::Modifiers::none());
        visual_context.simulate_click(center, crate::Modifiers::none());
        handle
            .update(cx, |view, _, _| {
                assert_eq!(view.clicks, 1);
                assert_eq!(view.actions, requests);
            })
            .expect("test window");
        visual_context.simulate_event(crate::KeyUpEvent {
            keystroke: crate::Keystroke::parse("enter").expect("Enter keystroke"),
        });
        handle
            .update(cx, |view, _, _| {
                assert_eq!(view.clicks, 2);
                assert_eq!(view.actions, requests);
            })
            .expect("test window");
    }

    #[gpui::test]
    fn rejects_queued_actions_after_a_control_is_disabled_or_removed(cx: &mut TestAppContext) {
        let handle = open_controls(cx);
        let slider_id = handle
            .update(cx, |view, window, cx| {
                let tree = rendered_tree(window);
                let (slider_id, _) = node_by_role(&tree, native_accesskit::Role::Slider);
                view.disabled = true;
                cx.notify();
                *slider_id
            })
            .expect("test window");
        let window_handle: AnyWindowHandle = handle.into();
        window_handle
            .update(cx, |_, window, cx| {
                request(window, cx, slider_id, Action::Focus, None);
                request(window, cx, slider_id, Action::Click, None);
                request(
                    window,
                    cx,
                    slider_id,
                    Action::SetValue,
                    Some(accesskit::ActionData::NumericValue(10.)),
                );
            })
            .expect("test window");
        handle
            .update(cx, |view, window, cx| {
                assert!(view.focus.is_rendered(window));
                assert!(!view.focus.is_focused(window));
                assert!(view.actions.is_empty());
                assert_eq!(view.clicks, 0);
                let tree = rendered_tree(window);
                let (id, slider) = node_by_role(&tree, native_accesskit::Role::Slider);
                assert_eq!(*id, slider_id);
                assert!(slider.is_disabled());
                for action in [
                    Action::Focus,
                    Action::Click,
                    Action::Increment,
                    Action::Decrement,
                    Action::SetValue,
                ] {
                    assert!(!slider.supports_action(action));
                }
                view.disabled = false;
                cx.notify();
            })
            .expect("test window");
        window_handle
            .update(cx, |_, window, cx| {
                request(window, cx, slider_id, Action::Focus, None)
            })
            .expect("test window");
        handle
            .update(cx, |view, window, cx| {
                assert!(view.focus.is_focused(window));
                view.remove_slider = true;
                cx.notify();
            })
            .expect("test window");
        window_handle
            .update(cx, |_, window, cx| {
                request(window, cx, slider_id, Action::Increment, None)
            })
            .expect("test window");
        handle
            .update(cx, |view, window, _| {
                assert!(!view.focus.is_rendered(window));
                assert!(view.actions.is_empty());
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
