//! KeyDispatch is where GPUI deals with binding actions to key events.
//!
//! The key pieces to making a key binding work are to define an action,
//! implement a method that takes that action as a type parameter,
//! and then to register the action during render on a focused node
//! with a keymap context:
//!
//! ```ignore
//! actions!(editor,[Undo, Redo]);
//!
//! impl Editor {
//!   fn undo(&mut self, _: &Undo, _window: &mut Window, _cx: &mut Context<Self>) { ... }
//!   fn redo(&mut self, _: &Redo, _window: &mut Window, _cx: &mut Context<Self>) { ... }
//! }
//!
//! impl Render for Editor {
//!   fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
//!     div()
//!       .track_focus(&self.focus_handle(cx))
//!       .key_context("Editor")
//!       .on_action(cx.listener(Editor::undo))
//!       .on_action(cx.listener(Editor::redo))
//!     ...
//!    }
//! }
//!```
//!
//! The keybindings themselves are managed independently by calling cx.bind_keys().
//! (Though mostly when developing Zed itself, you just need to add a new line to
//!  assets/keymaps/default-{platform}.json).
//!
//! ```ignore
//! cx.bind_keys([
//!   KeyBinding::new("cmd-z", Editor::undo, Some("Editor")),
//!   KeyBinding::new("cmd-shift-z", Editor::redo, Some("Editor")),
//! ])
//! ```
//!
//! With all of this in place, GPUI will ensure that if you have an Editor that contains
//! the focus, hitting cmd-z will Undo.
//!
//! In real apps, it is a little more complicated than this, because typically you have
//! several nested views that each register keyboard handlers. In this case action matching
//! bubbles up from the bottom. For example in Zed, the Workspace is the top-level view, which contains Pane's, which contain Editors. If there are conflicting keybindings defined
//! then the Editor's bindings take precedence over the Pane's bindings, which take precedence over the Workspace.
//!
//! In GPUI, keybindings are not limited to just single keystrokes, you can define
//! sequences by separating the keys with a space:
//!
//!  KeyBinding::new("cmd-k left", pane::SplitLeft, Some("Pane"))

use crate::{
    Action, ActionRegistry, App, DispatchPhase, EntityId, FocusId, KeyBinding, KeyContext,
    KeyDownEvent, Keymap, ModifiersChangedEvent, Window,
};
use collections::FxHashMap;
use smallvec::SmallVec;
use std::{
    any::{Any, TypeId},
    cell::RefCell,
    mem,
    ops::Range,
    rc::Rc,
};

/// ID of a node within `DispatchTree`. Note that these are **not** stable between frames, and so a
/// `DispatchNodeId` should only be used with the `DispatchTree` that provided it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct DispatchNodeId(usize);

pub(crate) struct DispatchTree {
    node_stack: Vec<DispatchNodeId>,
    pub(crate) context_stack: Vec<KeyContext>,
    view_stack: Vec<EntityId>,
    nodes: Vec<DispatchNode>,
    focusable_node_ids: FxHashMap<FocusId, DispatchNodeId>,
    view_node_ids: FxHashMap<EntityId, DispatchNodeId>,
    keymap: Rc<RefCell<Keymap>>,
    action_registry: Rc<ActionRegistry>,
}

#[derive(Default)]
pub(crate) struct DispatchNode {
        pub key_listeners: Vec<(u64, KeyListener)>,
    pub action_listeners: Vec<DispatchActionListener>,
    pub modifiers_changed_listeners: Vec<ModifiersChangedListener>,
    pub context: Option<KeyContext>,
    pub focus_id: Option<FocusId>,
    view_id: Option<EntityId>,
    parent: Option<DispatchNodeId>,
}

pub(crate) struct ReusedSubtree {
    old_range: Range<usize>,
    new_range: Range<usize>,
    contains_focus: bool,
}

impl ReusedSubtree {
    pub fn refresh_node_id(&self, node_id: DispatchNodeId) -> DispatchNodeId {
        debug_assert!(
            self.old_range.contains(&node_id.0),
            "node {} was not part of the reused subtree {:?}",
            node_id.0,
            self.old_range
        );
        DispatchNodeId((node_id.0 - self.old_range.start) + self.new_range.start)
    }

    pub fn try_refresh_node_id(&self, node_id: DispatchNodeId) -> Option<DispatchNodeId> {
        self.old_range
            .contains(&node_id.0)
            .then(|| self.refresh_node_id(node_id))
    }

    pub fn contains_focus(&self) -> bool {
        self.contains_focus
    }
}

#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) event: KeyDownEvent,
    pub(crate) bindings: SmallVec<[KeyBinding; 1]>,
}

type KeyListener = Rc<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App)>;
type ModifiersChangedListener = Rc<dyn Fn(&ModifiersChangedEvent, &mut Window, &mut App)>;

#[derive(Clone)]
pub(crate) struct DispatchActionListener {
    pub(crate) action_type: TypeId,
    pub(crate) action_discriminator: u64,
    pub(crate) listener: Rc<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App)>,
}

impl DispatchTree {
    pub fn new(keymap: Rc<RefCell<Keymap>>, action_registry: Rc<ActionRegistry>) -> Self {
        Self {
            node_stack: Vec::new(),
            context_stack: Vec::new(),
            view_stack: Vec::new(),
            nodes: Vec::new(),
            focusable_node_ids: FxHashMap::default(),
            view_node_ids: FxHashMap::default(),
            keymap,
            action_registry,
        }
    }

    pub fn clear(&mut self) {
        self.node_stack.clear();
        self.context_stack.clear();
        self.view_stack.clear();
        self.nodes.clear();
        self.focusable_node_ids.clear();
        self.view_node_ids.clear();
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn push_node(&mut self) -> DispatchNodeId {
        let parent = self.node_stack.last().copied();
        let node_id = DispatchNodeId(self.nodes.len());

        self.nodes.push(DispatchNode {
            parent,
            ..Default::default()
        });
        self.node_stack.push(node_id);
        node_id
    }

    pub fn set_active_node(&mut self, node_id: DispatchNodeId) {
        let next_node_parent = self.nodes[node_id.0].parent;
        while self.node_stack.last().copied() != next_node_parent && !self.node_stack.is_empty() {
            self.pop_node();
        }

        if self.node_stack.last().copied() == next_node_parent {
            self.node_stack.push(node_id);
            let active_node = &self.nodes[node_id.0];
            if let Some(view_id) = active_node.view_id {
                self.view_stack.push(view_id)
            }
            if let Some(context) = active_node.context.clone() {
                self.context_stack.push(context);
            }
        } else {
            debug_assert_eq!(self.node_stack.len(), 0);

            let mut current_node_id = Some(node_id);
            while let Some(node_id) = current_node_id {
                let node = &self.nodes[node_id.0];
                if let Some(context) = node.context.clone() {
                    self.context_stack.push(context);
                }
                if node.view_id.is_some() {
                    self.view_stack.push(node.view_id.unwrap());
                }
                self.node_stack.push(node_id);
                current_node_id = node.parent;
            }

            self.context_stack.reverse();
            self.view_stack.reverse();
            self.node_stack.reverse();
        }
    }

    pub fn set_key_context(&mut self, context: KeyContext) {
        self.active_node().context = Some(context.clone());
        self.context_stack.push(context);
    }

    pub fn set_focus_id(&mut self, focus_id: FocusId) {
        let node_id = *self.node_stack.last().unwrap();
        self.nodes[node_id.0].focus_id = Some(focus_id);
        self.focusable_node_ids.insert(focus_id, node_id);
    }

    pub fn set_view_id(&mut self, view_id: EntityId) {
        if self.view_stack.last().copied() != Some(view_id) {
            let node_id = *self.node_stack.last().unwrap();
            self.nodes[node_id.0].view_id = Some(view_id);
            self.view_node_ids.insert(view_id, node_id);
            self.view_stack.push(view_id);
        }
    }

    pub fn pop_node(&mut self) {
        let node = &self.nodes[self.active_node_id().unwrap().0];
        if node.context.is_some() {
            self.context_stack.pop();
        }
        if node.view_id.is_some() {
            self.view_stack.pop();
        }
        self.node_stack.pop();
    }

    fn move_node(&mut self, source: &mut DispatchNode) {
        self.push_node();
        if let Some(context) = source.context.clone() {
            self.set_key_context(context);
        }
        if let Some(focus_id) = source.focus_id {
            self.set_focus_id(focus_id);
        }
        if let Some(view_id) = source.view_id {
            self.set_view_id(view_id);
        }

        let target = self.active_node();
        target.key_listeners = mem::take(&mut source.key_listeners);
        target.action_listeners = mem::take(&mut source.action_listeners);
        target.modifiers_changed_listeners = mem::take(&mut source.modifiers_changed_listeners);
    }

    /// The index of the node being built, if any.
    pub fn active_node_index(&self) -> Option<usize> {
        self.node_stack.last().map(|node| node.0)
    }

    /// Give the nodes in `range`, built by a prepaint whose paint is being
    /// replayed, what that paint put on the matching nodes of `old` in
    /// `source`: key context and key, action and modifier listeners.
    ///
    /// Paint attaches those to the nodes prepaint made, so replaying a paint
    /// over a fresh prepaint leaves the new nodes bare. Pairs by position, and
    /// only when both ranges hold the same number of nodes; a node that already
    /// has listeners (moved here by a nested replay) keeps them.
    pub fn adopt_paint_listeners(
        &mut self,
        range: Range<usize>,
        source: &mut Self,
        old: Range<usize>,
    ) {
        if range.len() != old.len() || range.end > self.nodes.len() || old.end > source.nodes.len()
        {
            return;
        }
        for (target, source) in self.nodes[range].iter_mut().zip(&mut source.nodes[old]) {
            let bare = target.key_listeners.is_empty()
                && target.action_listeners.is_empty()
                && target.modifiers_changed_listeners.is_empty()
                && target.context.is_none();
            if bare {
                target.key_listeners = mem::take(&mut source.key_listeners);
                target.action_listeners = mem::take(&mut source.action_listeners);
                target.modifiers_changed_listeners =
                    mem::take(&mut source.modifiers_changed_listeners);
                target.context = source.context.take();
            }
        }
    }

    /// Replace what paint put on the nodes in `range` (key context, key,
    /// action and modifier listeners) with what it put on `source`'s nodes in
    /// `source_range`, pairing by position. Returns false, changing nothing,
    /// when the ranges differ in length.
    pub fn replace_paint_listeners(
        &mut self,
        range: Range<usize>,
        source: &mut Self,
        source_range: Range<usize>,
    ) -> bool {
        if range.len() != source_range.len()
            || range.end > self.nodes.len()
            || source_range.end > source.nodes.len()
        {
            return false;
        }
        for (target, source) in self.nodes[range]
            .iter_mut()
            .zip(&mut source.nodes[source_range])
        {
            target.key_listeners = mem::take(&mut source.key_listeners);
            target.action_listeners = mem::take(&mut source.action_listeners);
            target.modifiers_changed_listeners = mem::take(&mut source.modifiers_changed_listeners);
            target.context = source.context.take();
        }
        true
    }

    pub fn reuse_subtree(
        &mut self,
        old_range: Range<usize>,
        source: &mut Self,
        focus: Option<FocusId>,
    ) -> ReusedSubtree {
        let new_range = self.nodes.len()..self.nodes.len() + old_range.len();

        let mut contains_focus = false;
        let mut source_stack = vec![];
        for (source_node_id, source_node) in source
            .nodes
            .iter_mut()
            .enumerate()
            .skip(old_range.start)
            .take(old_range.len())
        {
            let source_node_id = DispatchNodeId(source_node_id);
            while let Some(source_ancestor) = source_stack.last() {
                if source_node.parent == Some(*source_ancestor) {
                    break;
                } else {
                    source_stack.pop();
                    self.pop_node();
                }
            }

            source_stack.push(source_node_id);
            if source_node.focus_id.is_some() && source_node.focus_id == focus {
                contains_focus = true;
            }
            self.move_node(source_node);
        }

        while !source_stack.is_empty() {
            source_stack.pop();
            self.pop_node();
        }

        ReusedSubtree {
            old_range,
            new_range,
            contains_focus,
        }
    }

    pub fn truncate(&mut self, index: usize) {
        for node in &self.nodes[index..] {
            if let Some(focus_id) = node.focus_id {
                self.focusable_node_ids.remove(&focus_id);
            }

            if let Some(view_id) = node.view_id {
                self.view_node_ids.remove(&view_id);
            }
        }
        self.nodes.truncate(index);
    }

    pub fn on_key_event(&mut self, discriminator: u64, listener: KeyListener) {
        self.active_node().key_listeners.push((discriminator, listener));
    }

    pub fn on_modifiers_changed(&mut self, listener: ModifiersChangedListener) {
        self.active_node()
            .modifiers_changed_listeners
            .push(listener);
    }

    pub fn on_action(
        &mut self,
        action_type: TypeId,
        action_discriminator: u64,
        listener: Rc<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App)>,
    ) {
        self.active_node()
            .action_listeners
            .push(DispatchActionListener {
                action_type,
                action_discriminator,
                listener,
            });
    }

    pub fn focus_contains(&self, parent: FocusId, child: FocusId) -> bool {
        if parent == child {
            return true;
        }

        if let Some(parent_node_id) = self.focusable_node_ids.get(&parent) {
            let mut current_node_id = self.focusable_node_ids.get(&child).copied();
            while let Some(node_id) = current_node_id {
                if node_id == *parent_node_id {
                    return true;
                }
                current_node_id = self.nodes[node_id.0].parent;
            }
        }
        false
    }

    pub fn available_actions(&self, target: DispatchNodeId) -> Vec<Box<dyn Action>> {
        let mut actions = Vec::<Box<dyn Action>>::new();
        for node_id in self.dispatch_path(target) {
            let node = &self.nodes[node_id.0];
            for DispatchActionListener { action_type, .. } in &node.action_listeners {
                if let Err(ix) = actions.binary_search_by_key(action_type, |a| a.as_any().type_id())
                {
                    let action = self.action_registry.build_action_type(action_type).ok();
                    if let Some(action) = action {
                        actions.insert(ix, action);
                    }
                }
            }
        }
        actions
    }

    pub fn is_action_available(&self, action: &dyn Action, target: DispatchNodeId) -> bool {
        for node_id in self.dispatch_path(target) {
            let node = &self.nodes[node_id.0];
            if node
                .action_listeners
                .iter()
                .any(|listener| listener.action_type == action.as_any().type_id())
            {
                return true;
            }
        }
        false
    }

    /// Returns key bindings that invoke an action on the currently focused element. Bindings are
    /// returned in the order they were added. For display, the last binding should take precedence.
    ///
    /// Bindings are only included if they are the highest precedence match for their keystrokes, so
    /// shadowed bindings are not included.
    pub fn bindings_for_action(
        &self,
        action: &dyn Action,
        context_stack: &[KeyContext],
    ) -> Vec<KeyBinding> {
        // Ideally this would return a `DoubleEndedIterator` to avoid `highest_precedence_*`
        // methods, but this can't be done very cleanly since keymap must be borrowed.
        let keymap = self.keymap.borrow();
        keymap
            .bindings_for_action(action)
            .filter(|binding| {
                Self::binding_matches_predicate_and_not_shadowed(&keymap, binding, context_stack)
            })
            .cloned()
            .collect()
    }

    /// Returns the highest precedence binding for the given action and context stack. This is the
    /// same as the last result of `bindings_for_action`, but more efficient than getting all bindings.
    pub fn highest_precedence_binding_for_action(
        &self,
        action: &dyn Action,
        context_stack: &[KeyContext],
    ) -> Option<KeyBinding> {
        let keymap = self.keymap.borrow();
        keymap
            .bindings_for_action(action)
            .rev()
            .find(|binding| {
                Self::binding_matches_predicate_and_not_shadowed(&keymap, binding, context_stack)
            })
            .cloned()
    }

    fn binding_matches_predicate_and_not_shadowed(
        keymap: &Keymap,
        binding: &KeyBinding,
        context_stack: &[KeyContext],
    ) -> bool {
        let (bindings, _) = keymap.bindings_for_input(&binding.keystrokes, context_stack);
        if let Some(found) = bindings.iter().next() {
            found.action.partial_eq(binding.action.as_ref())
        } else {
            false
        }
    }

    pub fn match_input(
        &self,
        input: &[KeyDownEvent],
        contexts: &[KeyContext],
        eligible: &impl Fn(&KeyBinding, &[KeyDownEvent]) -> bool,
    ) -> (SmallVec<[KeyBinding; 1]>, bool) {
        self.keymap
            .borrow()
            .bindings_for_input_filtered(input, contexts, |binding| eligible(binding, input))
    }

    pub fn replay_prefix(
        &self,
        input: &mut SmallVec<[KeyDownEvent; 1]>,
        max_strokes: usize,
        contexts: &[KeyContext],
        eligible: &impl Fn(&KeyBinding, &[KeyDownEvent]) -> bool,
    ) -> Replay {
        for length in (1..=max_strokes).rev() {
            let (bindings, _) = self.match_input(&input[..length], contexts, eligible);
            if !bindings.is_empty() {
                let event = input
                    .drain(..length)
                    .next_back()
                    .expect("matched prefix includes its triggering event");
                return Replay { event, bindings };
            }
        }
        Replay {
            event: input.remove(0),
            bindings: SmallVec::new(),
        }
    }

    pub(crate) fn is_in_subtree(&self, node: DispatchNodeId, root: DispatchNodeId) -> bool {
        let mut current = Some(node);
        while let Some(id) = current {
            if id == root {
                return true;
            }
            current = self.nodes.get(id.0).and_then(|node| node.parent);
        }
        false
    }

    pub fn dispatch_path(&self, target: DispatchNodeId) -> SmallVec<[DispatchNodeId; 32]> {
        let mut dispatch_path: SmallVec<[DispatchNodeId; 32]> = SmallVec::new();
        let mut current_node_id = Some(target);
        while let Some(node_id) = current_node_id {
            dispatch_path.push(node_id);
            current_node_id = self.nodes.get(node_id.0).and_then(|node| node.parent);
        }
        dispatch_path.reverse(); // Reverse the path so it goes from the root to the focused node.
        dispatch_path
    }

    pub fn focus_path(&self, focus_id: FocusId) -> SmallVec<[FocusId; 8]> {
        let mut focus_path: SmallVec<[FocusId; 8]> = SmallVec::new();
        let mut current_node_id = self.focusable_node_ids.get(&focus_id).copied();
        while let Some(node_id) = current_node_id {
            let node = self.node(node_id);
            if let Some(focus_id) = node.focus_id {
                focus_path.push(focus_id);
            }
            current_node_id = node.parent;
        }
        focus_path.reverse(); // Reverse the path so it goes from the root to the focused node.
        focus_path
    }

    /// The innermost view around the element `focus_id` names, in this frame,
    /// or `None` if no element here has that focus handle.
    pub fn focus_owner_view(&self, focus_id: FocusId) -> Option<EntityId> {
        let mut node_id = *self.focusable_node_ids.get(&focus_id)?;
        loop {
            let node = &self.nodes[node_id.0];
            if let Some(view_id) = node.view_id {
                return Some(view_id);
            }
            node_id = node.parent?;
        }
    }

    pub fn view_path_reversed(&self, view_id: EntityId) -> impl Iterator<Item = EntityId> {
        let mut current_node_id = self.view_node_ids.get(&view_id).copied();

        std::iter::successors(
            current_node_id.map(|node_id| self.node(node_id)),
            |node_id| Some(self.node(node_id.parent?)),
        )
        .filter_map(|node| node.view_id)
    }

    pub fn node(&self, node_id: DispatchNodeId) -> &DispatchNode {
        &self.nodes[node_id.0]
    }

    fn active_node(&mut self) -> &mut DispatchNode {
        let active_node_id = self.active_node_id().unwrap();
        &mut self.nodes[active_node_id.0]
    }

    pub fn focusable_node_id(&self, target: FocusId) -> Option<DispatchNodeId> {
        self.focusable_node_ids.get(&target).copied()
    }

    pub fn root_node_id(&self) -> DispatchNodeId {
        debug_assert!(!self.nodes.is_empty());
        DispatchNodeId(0)
    }

    pub fn active_node_id(&self) -> Option<DispatchNodeId> {
        self.node_stack.last().copied()
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        self as gpui, Element, ElementId, GlobalElementId, InspectorElementId,
        InteractiveElement as _, KeyDownEvent, Keystroke, LayoutId, PlatformInput,
        StatefulInteractiveElement as _, Style, div,
    };
    use core::panic;
    use std::{
        cell::{Cell, RefCell},
        ops::Range,
        rc::Rc,
    };

    use crate::{
        Action, ActionOrigin, ActionRegistry, App, Bounds, Context, DispatchTree, FocusHandle,
        InputHandler, IntoElement, KeyBinding, KeyBindingId, KeyBindingMetaIndex, KeyContext, Keymap,
        Pixels, Point, Render,
        TestAppContext, UTF16Selection, VisualTestContext, Window,
    };

    #[derive(PartialEq, Eq)]
    struct TestAction;

    impl Action for TestAction {
        fn name(&self) -> &'static str {
            "test::TestAction"
        }

        fn name_for_type() -> &'static str
        where
            Self: ::std::marker::Sized,
        {
            "test::TestAction"
        }

        fn partial_eq(&self, action: &dyn Action) -> bool {
            action.as_any().downcast_ref::<Self>() == Some(self)
        }

        fn boxed_clone(&self) -> std::boxed::Box<dyn Action> {
            Box::new(TestAction)
        }

        fn build(_value: serde_json::Value) -> anyhow::Result<Box<dyn Action>>
        where
            Self: Sized,
        {
            Ok(Box::new(TestAction))
        }
    }

    gpui::register_action!(TestAction);

    #[test]
    fn test_keybinding_for_action_bounds() {
        let keymap = Keymap::new(vec![KeyBinding::new(
            "cmd-n",
            TestAction,
            Some("ProjectPanel"),
        )]);

        let keymap = Rc::new(RefCell::new(keymap));

        let tree = DispatchTree::new(keymap, Rc::new(ActionRegistry::default()));

        let contexts = vec![
            KeyContext::parse("Workspace").unwrap(),
            KeyContext::parse("ProjectPanel").unwrap(),
        ];

        let keybinding = tree.bindings_for_action(&TestAction, &contexts);

        assert!(keybinding[0].action.partial_eq(&TestAction))
    }

    #[test]
    fn test_pending_has_binding_state() {
        let bindings = vec![
            KeyBinding::new("ctrl-b h", TestAction, None),
            KeyBinding::new("space", TestAction, Some("ContextA")),
            KeyBinding::new("space f g", TestAction, Some("ContextB")),
        ];
        let keymap = Rc::new(RefCell::new(Keymap::new(bindings)));
        let tree = DispatchTree::new(keymap, Rc::new(ActionRegistry::default()));

        let event = |key| KeyDownEvent {
            keystroke: Keystroke::parse(key).unwrap(),
            is_held: false,
            prefer_character_input: false,
        };
        let (bindings, pending) = tree.match_input(&[event("ctrl-b")], &[], &|_, _| true);
        assert!(pending);
        assert!(bindings.is_empty());

        let (bindings, pending) =
            tree.match_input(&[event("ctrl-b"), event("h")], &[], &|_, _| true);
        assert!(!pending);
        assert_eq!(bindings.len(), 1);

        let contexts = [KeyContext::parse("ContextB").unwrap()];
        let (bindings, pending) = tree.match_input(&[event("space")], &contexts, &|_, _| true);
        assert!(pending);
        assert!(bindings.is_empty());
    }

    #[derive(Clone)]
    struct CustomElement {
        focus_handle: FocusHandle,
        text: Rc<RefCell<String>>,
        marked: Rc<Cell<bool>>,
    }
    impl CustomElement {
        fn new(cx: &mut Context<Self>) -> Self {
            Self {
                focus_handle: cx.focus_handle(),
                text: Rc::default(),
                marked: Rc::default(),
            }
        }
    }
    impl Element for CustomElement {
        type RequestLayoutState = ();

        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            Some("custom".into())
        }
        fn source_location(&self) -> Option<&'static panic::Location<'static>> {
            None
        }
        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            window: &mut Window,
            cx: &mut App,
        ) -> (LayoutId, Self::RequestLayoutState) {
            (window.request_layout(Style::default(), [], cx), ())
        }
        fn prepaint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut Self::RequestLayoutState,
            window: &mut Window,
            cx: &mut App,
        ) -> Self::PrepaintState {
            window.set_focus_handle(&self.focus_handle, cx);
        }
        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut Self::RequestLayoutState,
            _: &mut Self::PrepaintState,
            window: &mut Window,
            cx: &mut App,
        ) {
            let mut key_context = KeyContext::default();
            key_context.add("Terminal");
            window.set_key_context(key_context);
            window.handle_input(&self.focus_handle, self.clone(), cx);
            window.on_action(std::any::TypeId::of::<TestAction>(), 0, |_, _, _, _| {});
        }
    }
    impl IntoElement for CustomElement {
        type Element = Self;

        fn into_element(self) -> Self::Element {
            self
        }
    }

    impl InputHandler for CustomElement {
        fn selected_text_range(
            &mut self,
            _: bool,
            _: &mut Window,
            _: &mut App,
        ) -> Option<UTF16Selection> {
            None
        }

        fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
            self.marked.get().then_some(0..1)
        }

        fn text_for_range(
            &mut self,
            _: Range<usize>,
            _: &mut Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<String> {
            None
        }

        fn replace_text_in_range(
            &mut self,
            replacement_range: Option<Range<usize>>,
            text: &str,
            _: &mut Window,
            _: &mut App,
        ) {
            if replacement_range.is_some() {
                unimplemented!()
            }
            self.marked.set(false);
            self.text.borrow_mut().push_str(text)
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            replacement_range: Option<Range<usize>>,
            new_text: &str,
            _: Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) {
            if replacement_range.is_some() {
                unimplemented!()
            }
            self.marked.set(!new_text.is_empty());
        }

        fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
            self.marked.set(false);
        }

        fn bounds_for_range(
            &mut self,
            _: Range<usize>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<Bounds<Pixels>> {
            None
        }

        fn character_index_for_point(
            &mut self,
            _: Point<Pixels>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<usize> {
            None
        }
    }
    impl Render for CustomElement {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.clone()
        }
    }

    #[crate::test]
    fn test_input_handler_pending(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.bind_keys([KeyBinding::new("ctrl-b", TestAction, Some("Terminal"))]);
            cx.bind_keys([KeyBinding::new("ctrl-b h", TestAction, Some("Terminal"))]);
        });
        let (test, cx) = cx.add_window_view(|_, cx| CustomElement::new(cx));
        let focus_handle = test.update(cx, |test, _| test.focus_handle.clone());
        cx.update(|window, cx| {
            window.focus(&focus_handle, cx);
            window.activate_window();
        });
        cx.simulate_keystrokes("ctrl-b [");
        test.update(cx, |test, _| assert_eq!(test.text.borrow().as_str(), "["))
    }

    crate::actions!(dispatch_regression, [Chord, Fallback, Direct]);

    fn send_key(cx: &mut VisualTestContext, stroke: &str, text: Option<&str>, is_held: bool) {
        let mut keystroke = Keystroke::parse(stroke).unwrap();
        keystroke.key_char = text.map(str::to_owned);
        cx.update(|window, cx| {
            let result = window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke,
                    is_held,
                    prefer_character_input: false,
                }),
                cx,
            );
            if result.propagate
                && let Some(text) = text
                && let Some(mut input_handler) = window.platform_window.take_input_handler()
            {
                input_handler.dispatch_input(text, window, cx);
                window.platform_window.set_input_handler(input_handler);
            }
        });
        cx.run_until_parked();
    }

    #[test]
    fn binding_dispatch_identity_is_independent_of_metadata() {
        let create = || KeyBinding::new("ctrl-k", crate::NoAction, None)
            .with_meta(KeyBindingMetaIndex(0));
        let unmanaged = create();
        let managed = create().with_dispatch_id();
        let other = create().with_dispatch_id();
        assert_eq!(unmanaged.dispatch_id(), None);
        assert_eq!(unmanaged.meta(), managed.meta());
        assert!(managed.dispatch_id().is_some());
        assert_ne!(managed.dispatch_id(), other.dispatch_id());
        assert_eq!(
            managed.dispatch_id(),
            managed.clone().with_dispatch_id().dispatch_id()
        );
    }

    #[crate::test]
    fn key_dispatch_preserves_repeat_and_nested_origin(cx: &mut TestAppContext) {
        struct ActionView {
            focus: FocusHandle,
            chord_id: Option<KeyBindingId>,
            trace: Rc<RefCell<Vec<(&'static str, ActionOrigin)>>>,
        }

        impl Render for ActionView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let focus = self.focus.clone();
                let chord_id = self.chord_id;
                let trace = self.trace.clone();
                div()
                    .track_focus(&self.focus)
                    .on_action(move |_: &Chord, window, cx| {
                        assert_eq!(cx.key_binding_id(), chord_id);
                        trace.borrow_mut().push(("chord", cx.action_origin()));
                        focus.dispatch_action(&Direct, window, cx);
                        assert_eq!(cx.key_binding_id(), chord_id);
                        trace.borrow_mut().push(("outer", cx.action_origin()));
                    })
                    .on_key_down({
                        let trace = self.trace.clone();
                        move |event, _, _| {
                            if event.keystroke.key == "o" {
                                trace.borrow_mut().push((
                                    "raw",
                                    ActionOrigin::Keyboard {
                                        is_held: event.is_held,
                                    },
                                ));
                            }
                        }
                    })
            }
        }

        let chord = KeyBinding::new("ctrl-k ctrl-s", Chord, None).with_dispatch_id();
        let fallback = KeyBinding::new("ctrl-k", Fallback, None).with_dispatch_id();
        let fallback_id = fallback.dispatch_id();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let (input, cx) = cx.add_window_view(|_, cx| ActionView {
            focus: cx.focus_handle(),
            chord_id: chord.dispatch_id(),
            trace: trace.clone(),
        });
        let focus = input.update(cx, |input, _| input.focus.clone());
        let _subscriptions = cx.update(|window, cx| {
            cx.bind_keys([
                fallback,
                chord,
                KeyBinding::new("ctrl-o a", Chord, None),
            ]);
            window.focus(&focus, cx);
            window.activate_window();

            cx.on_action({
                let trace = trace.clone();
                move |_: &Direct, cx| {
                    assert_eq!(cx.key_binding_id(), None);
                    trace.borrow_mut().push(("direct", cx.action_origin()));
                    cx.propagate();
                }
            });
            cx.on_action({
                let trace = trace.clone();
                move |_: &Fallback, cx| {
                    assert_eq!(cx.key_binding_id(), fallback_id);
                    trace.borrow_mut().push(("fallback", cx.action_origin()));
                }
            });
            let intercepted = {
                let trace = trace.clone();
                cx.intercept_keystrokes(move |event, _, _| {
                    trace.borrow_mut().push((
                        "intercept",
                        ActionOrigin::Keyboard {
                            is_held: event.is_held,
                        },
                    ));
                })
            };
            let observed = {
                let trace = trace.clone();
                cx.observe_keystrokes(move |event, _, _| {
                    if event.action.is_some() {
                        trace.borrow_mut().push((
                            "observed",
                            ActionOrigin::Keyboard {
                                is_held: event.is_held,
                            },
                        ));
                    }
                })
            };
            (intercepted, observed)
        });
        cx.run_until_parked();

        let fresh = ActionOrigin::Keyboard { is_held: false };
        let held = ActionOrigin::Keyboard { is_held: true };
        send_key(cx, "ctrl-k", None, false);
        send_key(cx, "ctrl-s", None, true);
        assert_eq!(
            trace.take(),
            [
                ("intercept", fresh),
                ("intercept", held),
                ("chord", held),
                ("direct", ActionOrigin::Programmatic),
                ("outer", held),
                ("observed", held),
            ]
        );

        send_key(cx, "ctrl-k", None, true);
        send_key(cx, "x", Some("x"), false);
        assert_eq!(
            trace.take(),
            [
                ("intercept", held),
                ("intercept", fresh),
                ("fallback", held),
                ("observed", held)
            ]
        );

        send_key(cx, "ctrl-k", None, true);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(
            trace.take(),
            [("intercept", held), ("fallback", held), ("observed", held)]
        );

        send_key(cx, "ctrl-o", None, true);
        send_key(cx, "x", None, false);
        assert_eq!(
            trace.take(),
            [("intercept", held), ("intercept", fresh), ("raw", held)]
        );

        cx.update(|_, cx| assert_eq!(cx.key_binding_id(), None));
        cx.dispatch_action(Direct);
        cx.dispatch_action(Direct);
        assert_eq!(
            trace.take(),
            [
                ("direct", ActionOrigin::Programmatic),
                ("direct", ActionOrigin::Programmatic)
            ]
        );
    }

    #[crate::test]
    fn key_dispatch_filters_pending_and_replayed_candidates(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| CustomElement::new(cx));
        let focus = input.update(cx, |input, _| input.focus_handle.clone());
        let allow_fallback = Rc::new(Cell::new(true));
        let allow_chord = Rc::new(Cell::new(false));
        let invocations = Rc::new(Cell::new(0));
        cx.update(|window, cx| {
            cx.bind_keys([
                KeyBinding::new("ctrl-k", Fallback, None),
                KeyBinding::new("ctrl-k ctrl-s", Chord, None),
                KeyBinding::new("a b", Chord, None),
                KeyBinding::new("ctrl-alt-e b", Chord, None),
            ]);
            cx.on_action({
                let invocations = invocations.clone();
                move |_: &Fallback, _| invocations.set(invocations.get() + 1)
            });
            cx.on_action(|_: &Chord, _| panic!("ineligible chord was invoked"));
            window.focus(&focus, cx);
            window.activate_window();
            window.set_key_binding_filter(
                {
                    let allow_fallback = allow_fallback.clone();
                    let allow_chord = allow_chord.clone();
                    move |binding, events, _, state, _, _| {
                        if state.accepts_text_input
                            && (state.is_composing
                                || events
                                    .iter()
                                    .any(|event| event.keystroke.key_char.is_some()))
                        {
                            return false;
                        }
                        if binding.action().partial_eq(&Fallback) {
                            allow_fallback.get()
                        } else {
                            allow_chord.get()
                        }
                    }
                },
                cx,
            );
        });

        send_key(cx, "ctrl-k", None, false);
        assert_eq!(invocations.get(), 1);
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));

        allow_chord.set(true);
        for (stroke, text) in [("a", "a"), ("ctrl-alt-e", "€")] {
            send_key(cx, stroke, Some(text), false);
            assert!(!cx.update(|window, _| window.has_pending_keystrokes()));
        }
        input.update(cx, |input, _| assert_eq!(*input.text.borrow(), "a€"));

        send_key(cx, "ctrl-k", None, false);
        assert!(cx.update(|window, _| window.has_pending_keystrokes()));
        allow_fallback.set(false);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(invocations.get(), 1);
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));

        allow_fallback.set(true);
        send_key(cx, "ctrl-k", None, false);
        allow_fallback.set(false);
        send_key(cx, "x", None, false);
        assert_eq!(invocations.get(), 1);

        cx.update(|window, cx| {
            window.clear_key_binding_filter(cx);
            let mut keystroke = Keystroke::parse("a").unwrap();
            keystroke.key_char = Some("a".to_owned());
            let result = window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke,
                    is_held: false,
                    prefer_character_input: true,
                }),
                cx,
            );
            assert!(result.propagate);
            assert!(!window.has_pending_keystrokes());
        });
    }

    #[crate::test]
    fn key_dispatch_rechecks_remaining_strokes_after_replay(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| CustomElement::new(cx));
        let focus = input.update(cx, |input, _| input.focus_handle.clone());
        let allow = Rc::new(Cell::new(true));
        cx.update(|window, cx| {
            window.focus(&focus, cx);
            window.activate_window();
            cx.bind_keys([
                KeyBinding::new("ctrl-k", Fallback, None),
                KeyBinding::new("ctrl-k ctrl-l", Chord, None),
                KeyBinding::new("x y", Direct, None),
            ]);
            cx.on_action({
                let allow = allow.clone();
                move |_: &Fallback, _| allow.set(false)
            });
            cx.on_action(|_: &Direct, _| panic!("replay used stale eligibility"));
            window.set_key_binding_filter(
                {
                    let allow = allow.clone();
                    move |binding, _, _, _, _, _| !binding.action().partial_eq(&Direct) || allow.get()
                },
                cx,
            );
        });

        send_key(cx, "ctrl-k", None, false);
        assert!(cx.update(|window, _| window.has_pending_keystrokes()));
        send_key(cx, "x", Some("x"), false);
        assert!(!allow.get());
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));
        input.update(cx, |input, _| assert_eq!(*input.text.borrow(), "x"));

        cx.update(|_, cx| {
            cx.bind_keys([
                KeyBinding::new("ctrl-k x z", Chord, None),
                KeyBinding::new("x", Direct, None),
            ]);
        });
        allow.set(true);
        send_key(cx, "ctrl-k", None, false);
        send_key(cx, "x", Some("x"), false);
        assert!(cx.update(|window, _| window.has_pending_keystrokes()));
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        assert!(!allow.get());
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));
        input.update(cx, |input, _| assert_eq!(*input.text.borrow(), "xx"));
    }

    #[crate::test]
    fn key_dispatch_keeps_nested_keyboard_propagation_independent(cx: &mut TestAppContext) {
        struct NestedInputView {
            focus: FocusHandle,
            handled: Rc<Cell<bool>>,
        }

        impl Render for NestedInputView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let handled = self.handled.clone();
                div()
                    .track_focus(&self.focus)
                    .on_action(|_: &Chord, window, cx| {
                        let outer_origin = cx.action_origin();
                        assert_eq!(outer_origin, ActionOrigin::Keyboard { is_held: false });
                        cx.propagate();
                        let result = window.dispatch_event(
                            PlatformInput::KeyDown(KeyDownEvent {
                                keystroke: Keystroke::parse("x").unwrap(),
                                is_held: true,
                                prefer_character_input: false,
                            }),
                            cx,
                        );
                        assert!(!result.propagate);
                        assert!(result.default_prevented);
                        assert_eq!(cx.action_origin(), outer_origin);
                    })
                    .on_action(move |_: &Direct, window, cx| {
                        assert_eq!(cx.action_origin(), ActionOrigin::Keyboard { is_held: true });
                        window.prevent_default();
                        handled.set(true);
                    })
            }
        }

        let handled = Rc::new(Cell::new(false));
        let (view, cx) = cx.add_window_view(|_, cx| NestedInputView {
            focus: cx.focus_handle(),
            handled: handled.clone(),
        });
        let focus = view.update(cx, |view, _| view.focus.clone());
        cx.update(|window, cx| {
            window.focus(&focus, cx);
            window.activate_window();
            cx.bind_keys([
                KeyBinding::new("ctrl-k", Chord, None),
                KeyBinding::new("x", Direct, None),
            ]);
            let result = window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: Keystroke::parse("ctrl-k").unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            assert!(result.propagate);
            assert!(!result.default_prevented);
            assert!(handled.get());
        });
    }

    #[crate::test]
    fn key_dispatch_discards_stale_input_on_same_focus_transitions(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| CustomElement::new(cx));
        let focus = input.update(cx, |input, _| input.focus_handle.clone());
        let invocations = Rc::new(Cell::new(0));
        let modal = Rc::new(Cell::new(false));
        cx.update(|window, cx| {
            cx.bind_keys([
                KeyBinding::new("ctrl-k", Fallback, None),
                KeyBinding::new("ctrl-k ctrl-s", Chord, None),
            ]);
            cx.on_action({
                let invocations = invocations.clone();
                move |_: &Chord, _| invocations.set(invocations.get() + 1)
            });
            cx.on_action(|_: &Fallback, _| panic!("cancelled input was replayed"));
            window.focus(&focus, cx);
            window.activate_window();
            window.set_key_binding_filter(
                {
                    let modal = modal.clone();
                    move |_, _, _, state, _, _| !modal.get() && !state.is_composing
                },
                cx,
            );
        });

        send_key(cx, "ctrl-k", None, false);
        assert!(cx.update(|window, _| window.has_pending_keystrokes()));
        cx.update(|window, cx| {
            modal.set(true);
            window.invalidate_pending_key_input(cx);
            modal.set(false);
            window.invalidate_pending_key_input(cx);
            assert!(focus.is_focused(window));
        });
        send_key(cx, "ctrl-s", None, false);
        assert_eq!(invocations.get(), 0);

        send_key(cx, "ctrl-k", None, false);
        assert!(cx.update(|window, _| window.has_pending_keystrokes()));
        // Call the same platform input wrapper as the native IME, outside an App update.
        let mut handler =
            cx.update(|window, _| window.platform_window.take_input_handler().unwrap());
        handler.replace_and_mark_text_in_range(None, "é", Some(1..1));
        cx.update(|window, _| window.platform_window.set_input_handler(handler));
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));
        send_key(cx, "ctrl-k", None, false);
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));

        let mut handler =
            cx.update(|window, _| window.platform_window.take_input_handler().unwrap());
        handler.unmark_text();
        cx.update(|window, _| window.platform_window.set_input_handler(handler));
        send_key(cx, "ctrl-s", None, false);
        assert_eq!(invocations.get(), 0);

        send_key(cx, "ctrl-k", None, false);
        let mut handler =
            cx.update(|window, _| window.platform_window.take_input_handler().unwrap());
        handler.commit_text("é");
        cx.update(|window, _| window.platform_window.set_input_handler(handler));
        assert!(!cx.update(|window, _| window.has_pending_keystrokes()));
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        input.update(cx, |input, _| assert_eq!(*input.text.borrow(), "é"));

        send_key(cx, "ctrl-k", None, false);
        send_key(cx, "ctrl-s", None, false);
        assert_eq!(invocations.get(), 1);
    }
}

#[cfg(test)]
impl DispatchTree {
    /// Node count and each node's key context, for comparing two frames.
    pub(crate) fn oracle_summary(&self) -> (usize, Vec<String>) {
        (
            self.nodes.len(),
            self.nodes
                .iter()
                .map(|node| {
                    format!(
                        "{:?} keys={} actions={} focus={}",
                        node.context,
                        node.key_listeners.len(),
                        node.action_listeners.len(),
                        node.focus_id.is_some()
                    )
                })
                .collect(),
        )
    }
}
