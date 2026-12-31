//! Div is the central, reusable element that most GPUI trees will be built from.
//! It functions as a container for other elements, and provides a number of
//! useful features for laying out and styling its children as well as binding
//! mouse events and action handlers. It is meant to be similar to the HTML `<div>`
//! element, but for GPUI.
//!
//! # Build your own div
//!
//! GPUI does not directly provide APIs for stateful, multi step events like `click`
//! and `drag`. We want GPUI users to be able to build their own abstractions for
//! their own needs. However, as a UI framework, we're also obliged to provide some
//! building blocks to make the process of building your own elements easier.
//! For this we have the [`Interactivity`] and the [`StyleRefinement`] structs, as well
//! as several associated traits. Together, these provide the full suite of Dom-like events
//! and Tailwind-like styling that you can use to build your own custom elements. Div is
//! constructed by combining these two systems into an all-in-one element.

use crate::accessibility::AccessibleActionListener;
use crate::instance::{ElementInstance, SiblingSegments};
use crate::layer::LayerItem;
use crate::time_ext::Instant;
use crate::util::ResultExt;
use crate::{
    AbsoluteLength, Action, Animation, AnyDrag, AnyElement, AnyTooltip, AnyView, App, Bounds, ClickEvent,
    ContentMask, DispatchPhase, Display, Element, ElementGeometry, ElementId, Entity, EntityId,
    FocusHandle, FrameEffectCallback, Global, GlobalElementId, Hitbox, HitboxBehavior, HitboxId,
    InspectorElementId, InstanceKey, IntoElement, Invalidation, IsZero, KeyContext, KeyDownEvent,
    KeyUpEvent, KeyboardButton, KeyboardClickEvent, LayerKey, LayerPolicy, LayoutId,
    ModifiersChangedEvent, MouseButton, MouseClickEvent, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Overflow, ParentElement, Pixels, Point, ReconcileKey, Render, ScrollWheelEvent,
    SharedString, Size, Style, StyleRefinement, Styled, Task, TooltipId, Visibility, Window,
    WindowControlArea, point, px, size,
};
use collections::{FxHashSet, HashMap};
use refineable::Refineable;
use smallvec::SmallVec;
use stacksafe::{StackSafe, stacksafe};
use std::{
    any::{Any, TypeId},
    cell::RefCell,
    cmp::Ordering,
    fmt::Debug,
    hash::{Hash, Hasher},
    marker::PhantomData,
    mem,
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use super::{ImageCacheProvider, transition::StyleTransition};

const DRAG_THRESHOLD: f64 = 2.;
const TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(500);
const HOVERABLE_TOOLTIP_HIDE_DELAY: Duration = Duration::from_millis(500);

/// The styling information for a given group.
pub struct GroupStyle {
    /// The identifier for this group.
    pub group: SharedString,

    /// The specific style refinement that this group would apply
    /// to its children.
    pub style: Box<StyleRefinement>,
}

/// An event for when a drag is moving over this element, with the given state type.
pub struct DragMoveEvent<T> {
    /// The mouse move event that triggered this drag move event.
    pub event: MouseMoveEvent,

    /// The bounds of this element.
    pub bounds: Bounds<Pixels>,
    drag: PhantomData<T>,
    dragged_item: Arc<dyn Any>,
}

impl<T: 'static> DragMoveEvent<T> {
    /// Returns the drag state for this event.
    pub fn drag<'b>(&self, cx: &'b App) -> &'b T {
        cx.active_drag
            .as_ref()
            .and_then(|drag| drag.value.downcast_ref::<T>())
            .expect("DragMoveEvent is only valid when the stored active drag is of the same type.")
    }

    /// An item that is about to be dropped.
    pub fn dragged_item(&self) -> &dyn Any {
        self.dragged_item.as_ref()
    }
}

impl Interactivity {
    fn accessible_properties(&mut self) -> &mut native_accesskit::Node {
        Rc::make_mut(self.accessible_properties.get_or_insert_with(Rc::default))
    }

    /// Create an `Interactivity`, capturing the caller location in debug mode.
    #[cfg(any(feature = "inspector", debug_assertions))]
    #[track_caller]
    pub fn new() -> Interactivity {
        Interactivity {
            source_location: Some(core::panic::Location::caller()),
            ..Default::default()
        }
    }

    /// Create an `Interactivity`, capturing the caller location in debug mode.
    #[cfg(not(any(feature = "inspector", debug_assertions)))]
    pub fn new() -> Interactivity {
        Interactivity::default()
    }

    /// Gets the source location of construction. Returns `None` when not in debug mode.
    pub fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            self.source_location
        }

        #[cfg(not(any(feature = "inspector", debug_assertions)))]
        {
            None
        }
    }

    /// Bind the given callback to the mouse down event for the given mouse button, during the bubble phase.
    /// The imperative API equivalent of [`InteractiveElement::on_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to the view state from this callback.
    pub fn on_mouse_down(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        let label = std::any::type_name_of_val(&listener);
        self.mouse_down_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == button
                    && hitbox.is_hovered(window)
                {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("mouse down", label));
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The imperative API equivalent of [`InteractiveElement::capture_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_any_mouse_down(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_down_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Capture && hitbox.is_hovered(window) {
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse down event for any button, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_any_mouse_down(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        let label = std::any::type_name_of_val(&listener);
        self.mouse_down_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("mouse down", label));
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse up event for the given button, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_up(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        let label = std::any::type_name_of_val(&listener);
        self.mouse_up_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == button
                    && hitbox.is_hovered(window)
                {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("mouse up", label));
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse up event for any button, during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_any_mouse_up(
        &mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_up_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Capture && hitbox.is_hovered(window) {
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse up event for any button, during the bubble phase.
    /// The imperative API equivalent to [`Interactivity::on_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_any_mouse_up(
        &mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_up_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse down event, on any button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_down_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_down_out(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_down_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Capture && !hitbox.contains(&window.mouse_position()) {
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to the mouse up event, for the given button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_up_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_up_out(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_up_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Capture
                    && event.button == button
                    && !hitbox.is_hovered(window)
                {
                    (listener)(event, window, cx);
                }
            }));
    }

    /// Bind the given callback to the mouse move event, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_move(
        &mut self,
        listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) {
        self.mouse_move_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    (listener)(event, window, cx);
                }
            }));
    }

    /// Bind the given callback to the mouse drag event of the given type. Note that this
    /// will be called for all move events, inside or outside of this element, as long as the
    /// drag was started with this element under the mouse. Useful for implementing draggable
    /// UIs that don't conform to a drag and drop style interaction, like resizing.
    /// The imperative API equivalent to [`InteractiveElement::on_drag_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drag_move<T>(
        &mut self,
        listener: impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static,
    ) where
        T: 'static,
    {
        self.mouse_move_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Capture
                    && let Some(drag) = &cx.active_drag
                    && drag.value.as_ref().type_id() == TypeId::of::<T>()
                {
                    (listener)(
                        &DragMoveEvent {
                            event: event.clone(),
                            bounds: hitbox.bounds,
                            drag: PhantomData,
                            dragged_item: Arc::clone(&drag.value),
                        },
                        window,
                        cx,
                    );
                }
            }));
    }

    /// Bind the given callback to scroll wheel events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_scroll_wheel`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_scroll_wheel(
        &mut self,
        listener: impl Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static,
    ) {
        let label = std::any::type_name_of_val(&listener);
        self.scroll_wheel_listeners
            .push(Box::new(move |event, phase, hitbox, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("scroll wheel", label));
                    (listener)(event, window, cx);
                }
            }));
    }

    /// Bind the given callback to an action dispatch during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_action<A: Action>(
        &mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) {
        let action_disc = crate::action_name_hash::<A>();
        self.action_listeners.push((
            TypeId::of::<A>(),
            action_disc,
            Box::new(move |action, phase, window, cx| {
                let action = unsafe { &*(action as *const dyn Any as *const A) };
                if phase == DispatchPhase::Capture {
                    (listener)(action, window, cx)
                } else {
                    cx.propagate();
                }
            }),
        ));
    }

    /// Bind the given callback to an action dispatch during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_action<A: Action>(&mut self, listener: impl Fn(&A, &mut Window, &mut App) + 'static) {
        let label = std::any::type_name_of_val(&listener);
        let action_disc = crate::action_name_hash::<A>();
        self.action_listeners.push((
            TypeId::of::<A>(),
            action_disc,
            Box::new(move |action, phase, window, cx| {
                let action = unsafe { &*(action as *const dyn Any as *const A) };
                if phase == DispatchPhase::Bubble {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("action", label));
                    (listener)(action, window, cx)
                }
            }),
        ));
    }

    /// Bind the given callback to an action dispatch, based on a dynamic action parameter
    /// instead of a type parameter. Useful for component libraries that want to expose
    /// action bindings to their users.
    /// The imperative API equivalent to [`InteractiveElement::on_boxed_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_boxed_action(
        &mut self,
        action: &dyn Action,
        listener: impl Fn(&dyn Action, &mut Window, &mut App) + 'static,
    ) {
        let action = action.boxed_clone();
        self.action_listeners.push((
            (*action).type_id(),
            0,
            Box::new(move |_, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    (listener)(&*action, window, cx)
                }
            }),
        ));
    }

    /// Bind the given callback to key down events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_key_down(
        &mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) {
        let label = std::any::type_name_of_val(&listener);
        self.key_down_listeners
            .push(Box::new(move |event, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("key down", label));
                    (listener)(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to key down events during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_key_down(
        &mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.key_down_listeners
            .push(Box::new(move |event, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    listener(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to key up events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_key_up(&mut self, listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static) {
        let label = std::any::type_name_of_val(&listener);
        self.key_up_listeners
            .push(Box::new(move |event, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("key up", label));
                    listener(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to key up events during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_key_up(
        &mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.key_up_listeners
            .push(Box::new(move |event, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    listener(event, window, cx)
                }
            }));
    }

    /// Bind the given callback to modifiers changing events.
    /// The imperative API equivalent to [`InteractiveElement::on_modifiers_changed`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_modifiers_changed(
        &mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) {
        self.modifiers_changed_listeners
            .push(Box::new(move |event, window, cx| {
                listener(event, window, cx)
            }));
    }

    /// Bind the given callback to drop events of the given type, whether or not the drag started on this element.
    /// The imperative API equivalent to [`InteractiveElement::on_drop`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drop<T: 'static>(&mut self, listener: impl Fn(&T, &mut Window, &mut App) + 'static) {
        self.drop_listeners.push((
            TypeId::of::<T>(),
            Box::new(move |dragged_value, window, cx| {
                listener(dragged_value.downcast_ref().unwrap(), window, cx);
            }),
        ));
    }

    /// Use the given predicate to determine whether or not a drop event should be dispatched to this element.
    /// The imperative API equivalent to [`InteractiveElement::can_drop`].
    pub fn can_drop(
        &mut self,
        predicate: impl Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static,
    ) {
        self.can_drop_predicate = Some(Box::new(predicate));
    }

    /// Bind the given callback to click events of this element.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_click(&mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static)
    where
        Self: Sized,
    {
        let label = std::any::type_name_of_val(&listener);
        self.click_listeners.push(Rc::new(move |event, window, cx| {
            let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Listener("click", label));
            listener(event, window, cx)
        }));
    }

    /// On drag initiation, this callback will be used to create a new view to render the dragged value for a
    /// drag and drop operation. This API should also be used as the equivalent of 'on drag start' with
    /// the [`Self::on_drag_move`] API.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_drag`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drag<T, W>(
        &mut self,
        value: T,
        constructor: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) where
        Self: Sized,
        T: 'static,
        W: 'static + Render,
    {
        debug_assert!(
            self.drag_listener.is_none(),
            "calling on_drag more than once on the same element is not supported"
        );
        self.drag_listener = Some((
            Arc::new(value),
            Box::new(move |value, offset, window, cx| {
                constructor(value.downcast_ref().unwrap(), offset, window, cx).into()
            }),
        ));
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_hover`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    /// Bind the given callback on drag enter and leave events for drags of type `D`.
    /// The boolean is `true` when a drag of type `D` enters the element and `false` when it leaves.
    /// Only fires while a drag of type `D` is active.
    pub fn on_drag_hover<D: 'static>(
        &mut self,
        listener: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) {
        self.drag_hover_listeners
            .push((TypeId::of::<D>(), Box::new(listener)));
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    /// Bind the given callback to fire when the mouse enters this element's bounds.
    /// Unlike on_hover, this fires regardless of whether a drag is active.
    pub fn on_mouse_enter(&mut self, listener: impl Fn(&mut Window, &mut App) + 'static) {
        self.mouse_enter_listeners.push(Box::new(listener));
    }

    /// Bind the given callback to fire when the mouse leaves this element's bounds.
    /// Unlike on_hover, this fires regardless of whether a drag is active.
    pub fn on_mouse_leave(&mut self, listener: impl Fn(&mut Window, &mut App) + 'static) {
        self.mouse_leave_listeners.push(Box::new(listener));
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    pub fn on_hover(&mut self, listener: impl Fn(&bool, &mut Window, &mut App) + 'static)
    where
        Self: Sized,
    {
        debug_assert!(
            self.hover_listener.is_none(),
            "calling on_hover more than once on the same element is not supported"
        );
        self.hover_listener = Some(Box::new(listener));
    }

    /// Use the given callback to construct a new tooltip view when the mouse hovers over this element.
    /// The imperative API equivalent to [`StatefulInteractiveElement::tooltip`].
    pub fn tooltip(&mut self, build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static)
    where
        Self: Sized,
    {
        debug_assert!(
            self.tooltip_builder.is_none(),
            "calling tooltip more than once on the same element is not supported"
        );
        self.tooltip_builder = Some(TooltipBuilder {
            build: Rc::new(build_tooltip),
            hoverable: false,
        });
    }

    /// Use the given callback to construct a new tooltip view when the mouse hovers over this element.
    /// The tooltip itself is also hoverable and won't disappear when the user moves the mouse into
    /// the tooltip. The imperative API equivalent to [`StatefulInteractiveElement::hoverable_tooltip`].
    pub fn hoverable_tooltip(
        &mut self,
        build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) where
        Self: Sized,
    {
        debug_assert!(
            self.tooltip_builder.is_none(),
            "calling tooltip more than once on the same element is not supported"
        );
        self.tooltip_builder = Some(TooltipBuilder {
            build: Rc::new(build_tooltip),
            hoverable: true,
        });
    }

    /// Block the mouse from all interactions with elements behind this element's hitbox. Typically
    /// `block_mouse_except_scroll` should be preferred.
    ///
    /// The imperative API equivalent to [`InteractiveElement::occlude`]
    pub fn occlude_mouse(&mut self) {
        self.hitbox_behavior = HitboxBehavior::BlockMouse;
    }

    /// Set the bounds of this element as a window control area for the platform window.
    /// The imperative API equivalent to [`InteractiveElement::window_control_area`]
    pub fn window_control_area(&mut self, area: WindowControlArea) {
        self.window_control = Some(area);
    }

    /// Block non-scroll mouse interactions with elements behind this element's hitbox.
    /// The imperative API equivalent to [`InteractiveElement::block_mouse_except_scroll`].
    ///
    /// See [`Hitbox::is_hovered`] for details.
    pub fn block_mouse_except_scroll(&mut self) {
        self.hitbox_behavior = HitboxBehavior::BlockMouseExceptScroll;
    }
}

/// A trait for elements that want to use the standard GPUI event handlers that don't
/// require any state.
pub trait InteractiveElement: Sized {
    /// Retrieve the interactivity state associated with this element
    fn interactivity(&mut self) -> &mut Interactivity;

    /// Set the author-provided identifier that accessibility clients can use to find this element.
    /// Keep it stable and unique among siblings in the accessibility tree.
    fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_author_id(id.into().as_str());
        self
    }

    /// Set supplementary information to announce alongside the accessible label.
    fn aria_description(mut self, description: impl Into<SharedString>) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_description(description.into().as_str());
        self
    }

    /// Report the element's text value to accessibility clients.
    fn aria_value(mut self, value: impl Into<SharedString>) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_value(value.into().as_str());
        self
    }

    /// Report the element's current numeric value.
    fn aria_numeric_value(mut self, value: f64) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_numeric_value(value);
        self
    }

    /// Report the lower bound of the element's numeric value.
    fn aria_min_numeric_value(mut self, value: f64) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_min_numeric_value(value);
        self
    }

    /// Report the upper bound of the element's numeric value.
    fn aria_max_numeric_value(mut self, value: f64) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_max_numeric_value(value);
        self
    }

    /// Report the step size for the element's numeric value.
    fn aria_numeric_value_step(mut self, step: f64) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_numeric_value_step(step);
        self
    }

    /// Report whether the element is expanded.
    fn aria_expanded(mut self, expanded: bool) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_expanded(expanded);
        self
    }

    /// Report whether the element is selected.
    fn aria_selected(mut self, selected: bool) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_selected(selected);
        self
    }

    /// Report the toggle state of the element.
    fn aria_toggled(mut self, toggled: crate::accesskit::Toggled) -> Self {
        self.interactivity()
            .accessible_properties()
            .set_toggled(toggled.into());
        self
    }

    /// Report whether the element is disabled and suppress accessibility actions while disabled.
    fn aria_disabled(mut self, disabled: bool) -> Self {
        let properties = self.interactivity().accessible_properties();
        if disabled {
            properties.set_disabled();
        } else {
            properties.clear_disabled();
        }
        self
    }

    /// Assign this element to a group of elements that can be styled together
    fn group(mut self, group: impl Into<SharedString>) -> Self {
        self.interactivity().group = Some(group.into());
        self
    }

    /// Assign this element an ID, so that it can be used with interactivity
    fn id(mut self, id: impl Into<ElementId>) -> Stateful<Self> {
        self.interactivity().element_id = Some(id.into());

        Stateful { element: self }
    }

    /// Track the focus state of the given focus handle on this element.
    /// If the focus handle is focused by the application, this element will
    /// apply its focused styles.
    fn track_focus(mut self, focus_handle: &FocusHandle) -> Self {
        self.interactivity().focusable = true;
        self.interactivity().tracked_focus_handle = Some(focus_handle.clone());
        self
    }

    /// Set whether this element is a tab stop.
    ///
    /// When false, the element remains in tab-index order but cannot be reached via keyboard navigation.
    /// Useful for container elements: focus the container, then call `window.focus_next()` to focus
    /// the first tab stop inside it while having the container element itself be unreachable via the keyboard.
    /// Should only be used with `tab_index`.
    fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.interactivity().tab_stop = tab_stop;
        self
    }

    /// Set index of the tab stop order, and set this node as a tab stop.
    /// This will default the element to being a tab stop. See [`Self::tab_stop`] for more information.
    /// This should only be used in conjunction with `tab_group`
    /// in order to not interfere with the tab index of other elements.
    fn tab_index(mut self, index: isize) -> Self {
        self.interactivity().focusable = true;
        self.interactivity().tab_index = Some(index);
        self.interactivity().tab_stop = true;
        self
    }

    /// Designate this div as a "tab group". Tab groups have their own location in the tab-index order,
    /// but for children of the tab group, the tab index is reset to 0. This can be useful for swapping
    /// the order of tab stops within the group, without having to renumber all the tab stops in the whole
    /// application.
    fn tab_group(mut self) -> Self {
        self.interactivity().tab_group = true;
        if self.interactivity().tab_index.is_none() {
            self.interactivity().tab_index = Some(0);
        }
        self
    }

    /// Set the keymap context for this element. This will be used to determine
    /// which action to dispatch from the keymap.
    fn key_context<C, E>(mut self, key_context: C) -> Self
    where
        C: TryInto<KeyContext, Error = E>,
        E: std::fmt::Display,
    {
        if let Some(key_context) = key_context.try_into().log_err() {
            self.interactivity().key_context = Some(key_context);
        }
        self
    }

    /// Apply the given style to this element when the mouse hovers over it
    fn hover(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        debug_assert!(
            self.interactivity().hover_style.is_none(),
            "hover style already set"
        );
        self.interactivity().hover_style = Some(Box::new(f(StyleRefinement::default())));
        self
    }

    /// Apply the given style to this element when the mouse hovers over a group member
    fn group_hover(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity().group_hover_style = Some(GroupStyle {
            group: group_name.into(),
            style: Box::new(f(StyleRefinement::default())),
        });
        self
    }

    /// Bind the given callback to the mouse down event for the given mouse button.
    /// The fluent API equivalent to [`Interactivity::on_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to the view state from this callback.
    fn on_mouse_down(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_down(button, listener);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Set a key that can be used to look up this element's bounds
    /// in the [`crate::VisualTestContext::debug_bounds`] map
    /// This is a noop in release builds
    fn debug_selector(mut self, f: impl FnOnce() -> String) -> Self {
        if crate::test_mode::active() {
            self.interactivity().debug_selector = Some(f());
        }
        self
    }

    #[cfg(not(any(test, feature = "test-support")))]
    /// Set a key that can be used to look up this element's bounds
    /// in the [`crate::VisualTestContext::debug_bounds`] map
    /// This is a noop in release builds
    #[inline]
    fn debug_selector(self, _: impl FnOnce() -> String) -> Self {
        self
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_any_mouse_down(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_any_mouse_down(listener);
        self
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::on_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_any_mouse_down(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_any_mouse_down(listener);
        self
    }

    /// Bind the given callback to the mouse up event for the given button, during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_up(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_up(button, listener);
        self
    }

    /// Bind the given callback to the mouse up event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_any_mouse_up(
        mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_any_mouse_up(listener);
        self
    }

    /// Bind the given callback to the mouse down event, on any button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The fluent API equivalent to [`Interactivity::on_mouse_down_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_down_out(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_down_out(listener);
        self
    }

    /// Bind the given callback to the mouse up event, for the given button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The fluent API equivalent to [`Interactivity::on_mouse_up_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_up_out(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_up_out(button, listener);
        self
    }

    /// Bind the given callback to the mouse move event, during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_mouse_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_move(
        mut self,
        listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_move(listener);
        self
    }

    /// Bind the given callback to the mouse drag event of the given type. Note that this
    /// will be called for all move events, inside or outside of this element, as long as the
    /// drag was started with this element under the mouse. Useful for implementing draggable
    /// UIs that don't conform to a drag and drop style interaction, like resizing.
    /// The fluent API equivalent to [`Interactivity::on_drag_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drag_move<T: 'static>(
        mut self,
        listener: impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_drag_move(listener);
        self
    }

    /// Bind the given callback to scroll wheel events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_scroll_wheel`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_scroll_wheel(
        mut self,
        listener: impl Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_scroll_wheel(listener);
        self
    }

    /// Capture the given action, before normal action dispatch can fire.
    /// The fluent API equivalent to [`Interactivity::capture_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_action<A: Action>(
        mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_action(listener);
        self
    }

    /// Bind the given callback to an action dispatch during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_action<A: Action>(
        mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_action(listener);
        self
    }

    /// Bind the given callback to an action dispatch, based on a dynamic action parameter
    /// instead of a type parameter. Useful for component libraries that want to expose
    /// action bindings to their users.
    /// The fluent API equivalent to [`Interactivity::on_boxed_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_boxed_action(
        mut self,
        action: &dyn Action,
        listener: impl Fn(&dyn Action, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_boxed_action(action, listener);
        self
    }

    /// Bind the given callback to key down events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_key_down(
        mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_key_down(listener);
        self
    }

    /// Bind the given callback to key down events during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_key_down(
        mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_key_down(listener);
        self
    }

    /// Bind the given callback to key up events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_key_up(
        mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_key_up(listener);
        self
    }

    /// Bind the given callback to key up events during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_key_up(
        mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_key_up(listener);
        self
    }

    /// Bind the given callback to modifiers changing events.
    /// The fluent API equivalent to [`Interactivity::on_modifiers_changed`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_modifiers_changed(
        mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_modifiers_changed(listener);
        self
    }

    /// Apply the given style when the given data type is dragged over this element
    fn drag_over<S: 'static>(
        mut self,
        f: impl 'static + Fn(StyleRefinement, &S, &mut Window, &mut App) -> StyleRefinement,
    ) -> Self {
        self.interactivity().drag_over_styles.push((
            TypeId::of::<S>(),
            Box::new(move |currently_dragged: &dyn Any, window, cx| {
                f(
                    StyleRefinement::default(),
                    currently_dragged.downcast_ref::<S>().unwrap(),
                    window,
                    cx,
                )
            }),
        ));
        self
    }

    /// Apply the given style when the given data type is dragged over this element's group
    fn group_drag_over<S: 'static>(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity().group_drag_over_styles.push((
            TypeId::of::<S>(),
            GroupStyle {
                group: group_name.into(),
                style: Box::new(f(StyleRefinement::default())),
            },
        ));
        self
    }

    /// Bind the given callback to drop events of the given type, whether or not the drag started on this element.
    /// The fluent API equivalent to [`Interactivity::on_drop`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drop<T: 'static>(
        mut self,
        listener: impl Fn(&T, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_drop(listener);
        self
    }

    /// Use the given predicate to determine whether or not a drop event should be dispatched to this element.
    /// The fluent API equivalent to [`Interactivity::can_drop`].
    fn can_drop(
        mut self,
        predicate: impl Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static,
    ) -> Self {
        self.interactivity().can_drop(predicate);
        self
    }

    /// Block the mouse from all interactions with elements behind this element's hitbox. Typically
    /// `block_mouse_except_scroll` should be preferred.
    /// The fluent API equivalent to [`Interactivity::occlude_mouse`].
    fn occlude(mut self) -> Self {
        self.interactivity().occlude_mouse();
        self
    }

    /// Set the bounds of this element as a window control area for the platform window.
    /// The fluent API equivalent to [`Interactivity::window_control_area`].
    fn window_control_area(mut self, area: WindowControlArea) -> Self {
        self.interactivity().window_control_area(area);
        self
    }

    /// Block non-scroll mouse interactions with elements behind this element's hitbox.
    /// The fluent API equivalent to [`Interactivity::block_mouse_except_scroll`].
    ///
    /// See [`Hitbox::is_hovered`] for details.
    fn block_mouse_except_scroll(mut self) -> Self {
        self.interactivity().block_mouse_except_scroll();
        self
    }

    /// Set the given styles to be applied when this element, specifically, is focused.
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn focus(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().focus_style = Some(Box::new(f(StyleRefinement::default())));
        self
    }

    /// Set the given styles to be applied when this element is inside another element that is focused.
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn in_focus(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().in_focus_style = Some(Box::new(f(StyleRefinement::default())));
        self
    }

    /// Set the given styles to be applied when this element is focused via keyboard navigation.
    /// This is similar to CSS's `:focus-visible` pseudo-class - it only applies when the element
    /// is focused AND the user is navigating via keyboard (not mouse clicks).
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn focus_visible(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().focus_visible_style = Some(Box::new(f(StyleRefinement::default())));
        self
    }
}

/// A trait for elements that want to use the standard GPUI interactivity features
/// that require state.
pub trait StatefulInteractiveElement: InteractiveElement {
    /// Expose this identified control with the given accessibility role.
    fn role(mut self, role: crate::Role) -> Self {
        self.interactivity().accessibility_role = role;
        self
    }

    /// Handle an accessibility action on this identified element. A `Click` handler takes
    /// precedence over regular click listeners for accessibility requests.
    fn on_a11y_action(
        mut self,
        action: crate::AccessibleAction,
        listener: impl Fn(Option<&crate::accesskit::ActionData>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity()
            .accessible_action_listeners
            .push((action.into(), Rc::new(listener)));
        self
    }

    /// Set this element to focusable.
    fn focusable(mut self) -> Self {
        self.interactivity().focusable = true;
        self
    }

    /// Make this element a retained layer: an explicit, independently
    /// invalidated unit of caching.
    ///
    /// ```ignore
    /// div().id("properties-panel").layer().child(expensive_content)
    /// ```
    ///
    /// A layer keeps the primitives it emitted and re-emits them on frames
    /// where nothing it depends on changed, skipping both its subtree's paint
    /// and the per-primitive `BoundsTree` insert that would re-derive z-order
    /// from scratch. It is on [`StatefulInteractiveElement`] rather than
    /// [`InteractiveElement`] on purpose: a layer's entire value is surviving
    /// across frames, so it must have a stable name, and `.id(..)` is what
    /// gives it one. Anonymous caching is what made the mechanism this replaces
    /// fragile.
    ///
    /// # Where to put the boundary
    ///
    /// **Separate content by update frequency, not only by visual grouping.**
    /// Ordering is invalidated per *layer*: if anything inside changes bounds,
    /// the whole layer's tree re-inserts and all of its primitives re-sort. A
    /// layer holding one 120Hz-animating element and a thousand static ones
    /// re-sorts all thousand every frame, and will look perfectly correct while
    /// being slower than no layer at all. Run with `WGPUI_LAYER_DEBUG=1` to see
    /// which layers are actually re-rendering.
    ///
    /// A layer under the pointer always re-renders, because hover styles are
    /// resolved during paint and no invalidation names them. Layers wrapping
    /// content the pointer sits over constantly buy nothing.
    ///
    /// Set `WGPUI_LAYERS=0` to make this a no-op passthrough.
    fn layer(mut self) -> Self {
        self.interactivity().layer = Some(LayerPolicy::default());
        self
    }

    /// [`Self::layer`], with a non-default policy.
    fn layer_with_policy(mut self, policy: LayerPolicy) -> Self {
        self.interactivity().layer = Some(policy);
        self
    }

    /// [`Self::layer`], plus a declaration of what the content is a function
    /// of.
    ///
    /// A plain `.layer()` re-renders whenever its view is notified, because a
    /// notified view re-runs `render` and produces a fresh description that
    /// nothing in this phase can compare against the old one. That is the safe
    /// default, and it is also useless for the case worth caching most: a view
    /// notified every frame for a reason that has nothing to do with this
    /// subtree. The level editor's viewport is notified on every engine frame
    /// because its *texture* advanced, while the chrome drawn over it —
    /// toolbars, gizmo buttons, graph overlays — is unchanged.
    ///
    /// `key` is that subtree's actual inputs. While it hashes equal, the layer
    /// composites even across a notify:
    ///
    /// ```ignore
    /// div()
    ///     .id("viewport-overlays")
    ///     .layer_keyed((selected_tool, show_grid, overlay_flags))
    ///     .child(expensive_chrome)
    /// ```
    ///
    /// **This is a claim you are making, and a wrong one shows as stale UI.**
    /// It is the same claim `.cached()` makes about a view, made about a
    /// subtree instead — narrower than hand-classifying invalidation axes at
    /// every `cx.notify()` site, because it is local, visible at the call site,
    /// and describes data rather than framework internals. Everything else
    /// still applies unchanged: geometry, entity dependencies, transform and
    /// the pointer all continue to force a re-render, so the key only has to
    /// cover what `render` reads.
    ///
    /// Run with `WGPUI_LAYER_DEBUG=1` and change something the key omits — the
    /// layer will fail to flash, which is what a missing dependency looks like.
    fn layer_keyed(mut self, key: impl std::hash::Hash) -> Self {
        use std::hash::Hasher as _;
        let mut hasher = collections::FxHasher::default();
        key.hash(&mut hasher);
        let interactivity = self.interactivity();
        interactivity.layer = Some(LayerPolicy::default());
        interactivity.layer_content_key = Some(hasher.finish());
        self
    }

    /// Set the overflow x and y to scroll.
    fn overflow_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.x = Some(Overflow::Scroll);
        self.interactivity().base_style.overflow.y = Some(Overflow::Scroll);
        self
    }

    /// Set the overflow x to scroll.
    fn overflow_x_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.x = Some(Overflow::Scroll);
        self
    }

    /// Set the overflow y to scroll.
    fn overflow_y_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.y = Some(Overflow::Scroll);
        self
    }

    /// Set the space to be reserved for rendering the scrollbar.
    ///
    /// This will only affect the layout of the element when overflow for this element is set to
    /// `Overflow::Scroll`.
    fn scrollbar_width(mut self, width: impl Into<AbsoluteLength>) -> Self {
        self.interactivity().base_style.scrollbar_width = Some(width.into());
        self
    }

    /// Track the scroll state of this element with the given handle.
    ///
    /// A scroll container promotes itself to a plain, unkeyed `.layer()`
    /// automatically unless one is already set — see
    /// [`crate::layer::auto_layers_enabled`] for exactly what this does and
    /// does not buy on its own, and `docs/scroll-free-by-default.md` for the
    /// reasoning. In short: this is the *safe* half of "scroll should be
    /// free" (instance reconciliation, local ordering for
    /// this subtree — real wins with no correctness claim attached). It does
    /// NOT auto-enable the texture-retained overscroll buffer
    /// (`.layer_with_policy(LayerPolicy { overdraw_margin, .. })`), which
    /// needs a `.layer_keyed(..)` dependency declaration only the caller can
    /// make correctly — see [`Self::layer_keyed`]'s doc comment. Call
    /// `.layer_keyed(..)` and `.layer_with_policy(..)` explicitly for that;
    /// they compose with this unchanged, since both only ever *set* the
    /// policy, and this only sets it when nothing already has.
    fn track_scroll(mut self, scroll_handle: &ScrollHandle) -> Self {
        self.interactivity().tracked_scroll_handle = Some(scroll_handle.clone());
        if crate::layer::auto_layers_enabled() && self.interactivity().layer.is_none() {
            self.interactivity().layer = Some(LayerPolicy::default());
        }
        self
    }

    /// Track the scroll state of this element with the given handle.
    fn anchor_scroll(mut self, scroll_anchor: Option<ScrollAnchor>) -> Self {
        self.interactivity().scroll_anchor = scroll_anchor;
        self
    }

    /// Set the given styles to be applied when this element is active.
    fn active(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().active_style = Some(Box::new(f(StyleRefinement::default())));
        self
    }

    /// Change gradually, over the duration and with the easing of `animation`,
    /// when the style of this element does: under the pointer, pressed, focused
    /// or because it is rendered with another one.
    ///
    /// This covers the background, the border color, the shadows and the
    /// opacity. Everything else changes at once, and so do gradients. An element
    /// appears with the style it has, without a transition.
    ///
    /// The view that has the element is rendered for each frame of the
    /// transition, so put many such elements in views of their own, or in ones
    /// that are [cached](crate::AnyView::cached).
    fn transition(mut self, animation: Animation) -> Self
    where
        Self: Sized,
    {
        self.interactivity().transition = Some(animation);
        self
    }

    /// Set the given styles to be applied when this element's group is active.
    fn group_active(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self
    where
        Self: Sized,
    {
        self.interactivity().group_active_style = Some(GroupStyle {
            group: group_name.into(),
            style: Box::new(f(StyleRefinement::default())),
        });
        self
    }

    /// Bind the given callback to click events of this element.
    /// The fluent API equivalent to [`Interactivity::on_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_click(mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().on_click(listener);
        self
    }

    /// On drag initiation, this callback will be used to create a new view to render the dragged value for a
    /// drag and drop operation. This API should also be used as the equivalent of 'on drag start' with
    /// the [`InteractiveElement::on_drag_move`] API.
    /// The callback also has access to the offset of triggering click from the origin of parent element.
    /// The fluent API equivalent to [`Interactivity::on_drag`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drag<T, W>(
        mut self,
        value: T,
        constructor: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) -> Self
    where
        Self: Sized,
        T: 'static,
        W: 'static + Render,
    {
        self.interactivity().on_drag(value, constructor);
        self
    }

    /// Bind the given callback on drag enter and leave events for drags of type `D`.
    /// The boolean is `true` when a drag of type `D` enters the element and `false` when it leaves.
    /// Only fires while a drag of type `D` is active.
    /// The fluent API equivalent to [`Interactivity::on_drag_hover`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drag_hover<D: 'static>(
        mut self,
        listener: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_drag_hover::<D>(listener);
        self
    }

    /// Bind the given callback to fire when the mouse enters this element's bounds.
    /// Unlike on_hover, this fires regardless of whether a drag is active.
    /// The fluent API equivalent to [`Interactivity::on_mouse_enter`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_enter(mut self, listener: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.interactivity().on_mouse_enter(listener);
        self
    }

    /// Bind the given callback to fire when the mouse leaves this element's bounds.
    /// Unlike on_hover, this fires regardless of whether a drag is active.
    /// The fluent API equivalent to [`Interactivity::on_mouse_leave`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_leave(mut self, listener: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.interactivity().on_mouse_leave(listener);
        self
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    /// The fluent API equivalent to [`Interactivity::on_hover`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_hover(mut self, listener: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().on_hover(listener);
        self
    }

    /// Use the given callback to construct a new tooltip view when the mouse hovers over this element.
    /// The fluent API equivalent to [`Interactivity::tooltip`].
    fn tooltip(mut self, build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().tooltip(build_tooltip);
        self
    }

    /// Use the given callback to construct a new tooltip view when the mouse hovers over this element.
    /// The tooltip itself is also hoverable and won't disappear when the user moves the mouse into
    /// the tooltip. The fluent API equivalent to [`Interactivity::hoverable_tooltip`].
    fn hoverable_tooltip(
        mut self,
        build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self
    where
        Self: Sized,
    {
        self.interactivity().hoverable_tooltip(build_tooltip);
        self
    }
}

pub(crate) type MouseDownListener =
    Box<dyn Fn(&MouseDownEvent, DispatchPhase, &Hitbox, &mut Window, &mut App) + 'static>;
pub(crate) type MouseUpListener =
    Box<dyn Fn(&MouseUpEvent, DispatchPhase, &Hitbox, &mut Window, &mut App) + 'static>;

pub(crate) type MouseMoveListener =
    Box<dyn Fn(&MouseMoveEvent, DispatchPhase, &Hitbox, &mut Window, &mut App) + 'static>;

pub(crate) type ScrollWheelListener =
    Box<dyn Fn(&ScrollWheelEvent, DispatchPhase, &Hitbox, &mut Window, &mut App) + 'static>;

pub(crate) type ClickListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub(crate) type DragListener =
    Box<dyn Fn(&dyn Any, Point<Pixels>, &mut Window, &mut App) -> AnyView + 'static>;

type DropListener = Box<dyn Fn(&dyn Any, &mut Window, &mut App) + 'static>;

type CanDropPredicate = Box<dyn Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct TooltipBuilder {
    build: Rc<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>,
    hoverable: bool,
}

pub(crate) type KeyDownListener =
    Box<dyn Fn(&KeyDownEvent, DispatchPhase, &mut Window, &mut App) + 'static>;

pub(crate) type KeyUpListener =
    Box<dyn Fn(&KeyUpEvent, DispatchPhase, &mut Window, &mut App) + 'static>;

pub(crate) type ModifiersChangedListener =
    Box<dyn Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static>;

pub(crate) type ActionListener =
    Box<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static>;

/// Construct a new [`Div`] element
#[track_caller]
pub fn div() -> Div {
    Div {
        interactivity: Interactivity::new(),
        children: SmallVec::default(),
        prepaint_listener: None,
        on_frame: None,
        image_cache: None,
        accessibility_label: None,
    }
}

/// A [`Div`] element, the all-in-one element for building complex UIs in GPUI
pub struct Div {
    interactivity: Interactivity,
    children: SmallVec<[StackSafe<AnyElement>; 2]>,
    prepaint_listener: Option<Box<dyn Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + 'static>>,
    on_frame: Option<FrameEffectCallback>,
    image_cache: Option<Box<dyn ImageCacheProvider>>,
    accessibility_label: Option<Box<SharedString>>,
}

impl Div {
    /// Preserve the label for accessibility metadata readers.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.accessibility_label = Some(Box::new(label.into()));
        self
    }

    /// Add a listener to be called when the children of this `Div` are prepainted.
    /// This allows you to store the [`Bounds`] of the children for later use.
    pub fn on_children_prepainted(
        mut self,
        listener: impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.prepaint_listener = Some(Box::new(listener));
        self
    }

    /// Register a callback that runs on every frame this element participates
    /// in, cached or not, with resolved geometry.
    ///
    /// Geometry stashing and external-state publication belong here, not in
    /// [`Self::on_children_prepainted`] or a prepaint closure. Those run only
    /// when the element is actually walked, so a cached ancestor silently stops
    /// them — which is how a viewport that recorded its bounds in prepaint and
    /// read them back in a click handler ended up normalising the cursor
    /// against last-seen geometry.
    ///
    /// The callback is `Fn`, not `FnMut`, because it outlives the element: it
    /// is recorded on the frame and re-invoked when a cached ancestor replays
    /// instead of re-rendering. Mutate through a `RefCell`/`Cell`, which is
    /// what geometry stashing does anyway.
    ///
    /// It runs during [`DrawPhase::Effects`](crate::DrawPhase), where building
    /// elements is illegal by construction: it receives resolved geometry and
    /// returns nothing, and calling `request_layout`, any `paint_*`, or
    /// `with_element_state` from it trips a debug assertion.
    pub fn on_frame(
        mut self,
        callback: impl Fn(ElementGeometry, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_frame = Some(Rc::new(callback));
        self
    }

    /// Add an image cache at the location of this div in the element tree.
    pub fn image_cache(mut self, cache: impl ImageCacheProvider) -> Self {
        self.image_cache = Some(Box::new(cache));
        self
    }
}

/// A frame state for a `Div` element, which contains layout IDs for its children.
///
/// This struct is used internally by the `Div` element to manage the layout state of its children
/// during the UI update cycle. It holds a small vector of `LayoutId` values, each corresponding to
/// a child element of the `Div`. These IDs are used to query the layout engine for the computed
/// bounds of the children after the layout phase is complete.
pub struct DivFrameState {
    child_layout_ids: SmallVec<[LayoutId; 2]>,
    /// Parallel to `child_layout_ids`: which children `request_layout`
    /// contained (#96, docs/scroll-free-by-default.md §0.-2) rather than
    /// laying out for real. Empty when this div isn't a buffered scroll
    /// container — the common case, and the cheap one to check.
    child_contained: SmallVec<[bool; 2]>,
}

/// [`Div`]'s [`Element::PrepaintState`] (#92).
///
/// Extended beyond a bare `Option<Hitbox>` to also carry, per child, the
/// reconciliation decision `prepaint` made — see [`ChildReconciliation`] for
/// why `paint` must reuse this rather than deciding again.
pub struct DivPrepaintState {
    buffer_mask: Option<ContentMask<Pixels>>,
    hitbox: Option<Hitbox>,
    child_reconciliation: SmallVec<[ChildReconciliation; 2]>,
}

/// What `prepaint_reconciled_child` decided for one child, for
/// `paint_reconciled_child` to act on consistently (#92).
///
/// Threaded from `prepaint` to `paint` through [`DivPrepaintState`] rather
/// than recomputed independently in `paint`: recomputing would read
/// `Layer::instances` *after* `prepaint`'s own rebuild branch has already
/// overwritten the entry for any rebuilt child, so a fresh comparison there
/// would trivially "match" against itself regardless of what actually
/// happened — silently desyncing from the decision `prepaint` already acted
/// on and, for a child that was actually reused, tricking `paint` into
/// calling `Element::paint` on a child whose `Drawable` phase state machine
/// never advanced past `prepaint` this frame, which panics.
enum ChildReconciliation {
    /// No layer is active, instances are disabled, or this child opted out of
    /// `diff_key`. `paint` must call `child.paint` normally, exactly as before
    /// this phase existed.
    Untracked,
    /// `request_layout` contained this child (#96,
    /// docs/scroll-free-by-default.md §0.-2): it's outside the buffered
    /// scroll container's visible+margin window and got a placeholder Taffy
    /// leaf instead of a real layout. `prepaint` never ran for it either —
    /// nothing here to reconcile — so `paint` skips it too. No hitbox, no
    /// primitives: correct, since it has no visible pixels this frame by
    /// construction.
    Contained,
    /// `prepaint` found this child unchanged and skipped its `prepaint`
    /// entirely. `paint` must likewise skip `child.paint` and instead replay
    /// the items and paint range of the record it validated.
    ///
    /// Copied out at prepaint: another element addressed by the same
    /// `InstanceKey` and painted first overwrites the record with a range into
    /// the frame being built, which must never index the rendered one.
    Reused {
        layer: LayerKey,
        key: InstanceKey,
        items: Vec<LayerItem>,
        paint_range: Range<crate::PaintIndex>,
    },
    /// `prepaint` ran this child's `prepaint` normally (rebuilding or seeing
    /// it for the first time) and computed everything an `ElementInstance`
    /// needs *except* what only `paint` can observe (`items`).
    ///
    /// Carried by value rather than written into `Layer::instances` at
    /// prepaint time, because the `Layer` record itself may not exist yet: it
    /// is created lazily by `Window::record_layer`, called from `Div::paint`
    /// — on a layer's *first* frame there is nothing in `Window::layers` to
    /// write into until paint has run. `paint`'s own `Rebuilt` branch is
    /// where the record is guaranteed to exist (it was just created, at the
    /// latest, by the `record_layer` call this whole child walk is nested
    /// inside), so that is where the complete `ElementInstance` is finally
    /// constructed and inserted.
    Rebuilt {
        layer: LayerKey,
        key: InstanceKey,
        diff_key: Box<dyn ReconcileKey>,
        bounds: Bounds<Pixels>,
        content_mask: ContentMask<Pixels>,
        accessed_entities: FxHashSet<EntityId>,
    },
}

/// Interactivity state displayed an manipulated in the inspector.
#[derive(Clone)]
pub struct DivInspectorState {
    /// The inspected element's base style. This is used for both inspecting and modifying the
    /// state. In the future it will make sense to separate the read and write, possibly tracking
    /// the modifications.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub base_style: Box<StyleRefinement>,
    /// Inspects the bounds of the element.
    pub bounds: Bounds<Pixels>,
    /// Size of the children of the element, or `bounds.size` if it has no children.
    pub content_size: Size<Pixels>,
}

impl Styled for Div {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.interactivity.base_style
    }
}

impl InteractiveElement for Div {
    fn interactivity(&mut self) -> &mut Interactivity {
        &mut self.interactivity
    }
}

impl StatefulInteractiveElement for Div {}

impl ParentElement for Div {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children
            .extend(elements.into_iter().map(StackSafe::new))
    }
}

impl Element for Div {
    type RequestLayoutState = DivFrameState;
    type PrepaintState = DivPrepaintState;

    fn a11y_role(&self) -> Option<crate::Role> {
        Some(self.interactivity.accessibility_role).filter(|role| *role != crate::Role::None)
    }

    fn write_a11y_info(&self, node: &mut crate::accesskit::Node) {
        if let Some(label) = &self.accessibility_label {
            node.set_label(label.as_str());
        }
    }

    fn id(&self) -> Option<ElementId> {
        self.interactivity.element_id.clone()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.interactivity.source_location()
    }

    #[stacksafe]
    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child_layout_ids = SmallVec::new();

        let image_cache = self
            .image_cache
            .as_mut()
            .map(|provider| provider.provide(window, cx));

        // Containment window (#96, docs/scroll-free-by-default.md §0.-2):
        // set up once, read-only, before anything below takes `&mut
        // self.interactivity`/`&mut self.children` — costs one `is_some()`
        // check and nothing else for the overwhelming common case (anything
        // that isn't a buffered scroll container). Deciding per child
        // in-line in the loop below, rather than building a
        // `Vec<ChildContainment>` up front, avoids a heap allocation and a
        // second full pass over the child list every single frame — real
        // overhead at 10,000 children that a two-pass version was paying
        // whether or not anything actually changed.
        let mut containment_window =
            self.interactivity
                .tracked_scroll_handle
                .as_ref()
                .and_then(|handle| {
                    let margin = self
                        .interactivity
                        .layer
                        .as_ref()
                        .map(|policy| policy.overdraw_margin)
                        .filter(|margin| *margin != Size::default())?;
                    let viewport = handle.bounds().size;
                    if viewport.height <= px(0.) {
                        // No prior frame to base an estimate on yet (first mount
                        // before this container has ever been measured) — every
                        // child gets a real layout this frame, same as always.
                        return None;
                    }
                    Some(super::scroll_buffer::ContainmentWindow::new(
                        handle.offset().y,
                        viewport.height,
                        margin.height,
                    ))
                });
        let mut child_contained: SmallVec<[bool; 2]> = SmallVec::new();

        let request = |window: &mut Window| {
            self.interactivity.request_layout(
                global_id,
                inspector_id,
                window,
                cx,
                |style, window, cx| {
                    window.with_text_style(style.text_style().cloned(), |window| {
                        child_layout_ids = self
                            .children
                            .iter_mut()
                            .map(|child| {
                                let contained_size = containment_window.as_mut().and_then(|w| {
                                    match w.decide(child.inner_estimated_size(window)) {
                                        super::scroll_buffer::ChildContainment::Contained(size) => {
                                            Some(size)
                                        }
                                        super::scroll_buffer::ChildContainment::Real => None,
                                    }
                                });
                                child_contained.push(contained_size.is_some());
                                if let Some(size) = contained_size {
                                    // Skipped entirely: no reconciliation, no
                                    // style resolution, no recursion into this
                                    // child's subtree — just a leaf Taffy node
                                    // reporting the size `estimated_size`
                                    // already knew for free. `prepaint`/`paint`
                                    // must also skip this child; see
                                    // `child_contained` above.
                                    window.request_layout(
                                        Style {
                                            size: Size {
                                                width: crate::Length::Definite(size.width.into()),
                                                height: crate::Length::Definite(size.height.into()),
                                            },
                                            ..Style::default()
                                        },
                                        [],
                                        cx,
                                    )
                                } else {
                                    child.request_layout(window, cx)
                                }
                            })
                            .collect::<SmallVec<_>>();

                        window.request_layout(style, child_layout_ids.iter().copied(), cx)
                    })
                },
            )
        };

        let layout_id = window.with_image_cache(image_cache, request);

        (
            layout_id,
            DivFrameState {
                child_layout_ids,
                child_contained,
            },
        )
    }

    #[stacksafe]
    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> DivPrepaintState {
        let mut buffer_mask = None;
        let has_prepaint_listener = self.prepaint_listener.is_some();
        let mut children_bounds = Vec::with_capacity(if has_prepaint_listener {
            request_layout.child_layout_ids.len()
        } else {
            0
        });

        let mut child_min = point(Pixels::MAX, Pixels::MAX);
        let mut child_max = Point::default();
        if let Some(handle) = self.interactivity.scroll_anchor.as_ref() {
            *handle.last_origin.borrow_mut() = bounds.origin - window.element_offset();
        }
        let content_size = if request_layout.child_layout_ids.is_empty() {
            bounds.size
        } else if let Some(scroll_handle) = self.interactivity.tracked_scroll_handle.as_ref() {
            let mut state = scroll_handle.0.borrow_mut();
            state.child_bounds = Vec::with_capacity(request_layout.child_layout_ids.len());
            for child_layout_id in &request_layout.child_layout_ids {
                let child_bounds = window.layout_bounds(*child_layout_id);
                child_min = child_min.min(&child_bounds.origin);
                child_max = child_max.max(&child_bounds.bottom_right());
                state.child_bounds.push(child_bounds);
            }
            (child_max - child_min).into()
        } else {
            for child_layout_id in &request_layout.child_layout_ids {
                let child_bounds = window.layout_bounds(*child_layout_id);
                child_min = child_min.min(&child_bounds.origin);
                child_max = child_max.max(&child_bounds.bottom_right());

                if has_prepaint_listener {
                    children_bounds.push(child_bounds);
                }
            }
            (child_max - child_min).into()
        };

        if let Some(scroll_handle) = self.interactivity.tracked_scroll_handle.as_ref() {
            scroll_handle.scroll_to_active_item();
        }

        let layer_key = self
            .interactivity
            .layer
            .as_ref()
            .zip(global_id)
            .map(|(_, global_id)| LayerKey::from_global_element_id(global_id));

        // Populated by the child loop below and carried out through the two
        // enclosing closures via this `&mut` capture — `Div::paint`'s own
        // child loop needs, per child, the exact same reuse-or-rebuild
        // decision this one already made, not a fresh one (#92). Redeciding
        // independently in `paint` would read `layer.instances[key]` *after*
        // this loop has already overwritten it for rebuilt children, which
        // would trivially "match" against itself and desync from what
        // actually ran — see `ChildReconciliation`'s doc comment.
        let mut child_reconciliation: SmallVec<[ChildReconciliation; 2]> = SmallVec::new();

        // Read before `interactivity.prepaint` takes its borrow; the closure
        // below captures `children` mutably.
        let is_scroll_container = self.interactivity.scroll_offset.is_some();

        let prepaint = |window: &mut Window| {
            self.interactivity.prepaint(
                global_id,
                inspector_id,
                bounds,
                content_size,
                window,
                cx,
                |style, scroll_offset, hitbox, window, cx| {
                    if style.display == Display::None {
                        return hitbox;
                    }

                    // Overscroll buffer (#96): a scroll container under a
                    // buffered layer joins the same protocol the virtualized
                    // lists use. When the enclosing texture-retained layer is
                    // about to composite shifted, skip the children entirely —
                    // they are already recorded in the layer's texture, and
                    // scrolling this frame costs one content offset, not a
                    // re-record. The skipped children keep their hitboxes,
                    // listeners and paint ranges from the frame the texture
                    // was rendered; the composite replays those.
                    //
                    // Gated on this element actually being a scroll container:
                    // a static div under a buffered layer has nothing to shift,
                    // and consulting the buffer with a constant offset would
                    // only churn the anchor bookkeeping.
                    //
                    // Note the pairing this needs to actually reach `Skip`: a
                    // wheel tick notifies the view, and a *plain* `.layer()`
                    // treats any notified view as rebuilt — so a buffered
                    // scroller must be `.layer_keyed(..)` over everything its
                    // content depends on EXCEPT the scroll offset. With the key,
                    // the notify that scroll itself produces composites instead
                    // of re-recording.
                    let mut buffer_record_margin: Option<Size<Pixels>> = None;
                    if is_scroll_container {
                        let frame = super::scroll_buffer::prepare_scroll_buffer(
                            window,
                            bounds,
                            scroll_offset,
                        );
                        if matches!(frame, super::scroll_buffer::ScrollBufferFrame::Skip) {
                            return hitbox;
                        }
                        // Not a shift frame: every child is about to be laid
                        // out regardless of `frame`'s margin, because a plain
                        // div's children are a real, fully-materialized Vec —
                        // "lay out the buffer range" only bounds cost for
                        // virtualized lists (`uniform_list`/`virtual_list`/
                        // `h_list`), which synthesize just that range. A
                        // buffered plain div still pays this cost on every
                        // refill (first mount, every resize, every scroll
                        // past the margin), scaling with total child count —
                        // see docs/scroll-free-by-default.md §0.-1.3, measured
                        // at ~1.3s per refill for 10,000 rows. Warn once so
                        // this footgun is visible in development instead of
                        // discovered as "scrolling is laggy" in production.
                        #[cfg(debug_assertions)]
                        {
                            const LARGE_UNBOUNDED_REFILL: usize = 500;
                            if self.children.len() > LARGE_UNBOUNDED_REFILL {
                                warn_unbounded_buffered_refill_once(self.children.len());
                            }
                        }
                        if let super::scroll_buffer::ScrollBufferFrame::Buffer { margin } = frame {
                            buffer_record_margin = Some(margin);
                        }
                    }

                    // A confirmed record frame (#96): widen the active
                    // content_mask to the buffer's full extent — viewport +
                    // margin, not just the viewport — for exactly this
                    // child loop, replacing rather than intersecting with
                    // the ambient (viewport-only) mask. Otherwise every row
                    // painted into the margin band, positioned there by
                    // `with_element_offset` below, has bounds outside its
                    // own content_mask and `Scene::insert_primitive` drops
                    // it before it ever reaches this layer's item list —
                    // margin content silently never bakes, and the buffer
                    // only ever covers whatever happened to overlap the
                    // viewport at record time (docs/scroll-free-by-default.md
                    // §0.-4). Gated on rasterization actually applying: only
                    // a texture-retained composite re-clips downstream
                    // (`paint_layer_texture_surface`'s `visible_bounds`) —
                    // the legacy composite re-emits each primitive under its
                    // own recorded mask with no such backstop, so an
                    // unclamped mask there would paint margin rows visibly
                    // past the true viewport. `Interactivity::prepaint`'s
                    // own (still ambient-intersected) widening is what this
                    // replaces; see its doc comment for why it can't do this
                    // unclamped widening itself.
                    let widened_mask = buffer_record_margin
                        .filter(|_| {
                            crate::layer::rasterization_enabled()
                                && crate::scene_pack::slabs_enabled()
                        })
                        .map(|margin| {
                            let mut mask = window.content_mask();
                            mask.bounds = crate::layer::inflate_bounds(mask.bounds, margin);
                            mask
                        });
                    buffer_mask = widened_mask;

                    let mut paint_children = |window: &mut Window| {
                        window.with_element_offset(scroll_offset, |window| {
                            let mut segments = SiblingSegments::default();
                            for (index, (child, child_layout_id)) in self
                                .children
                                .iter_mut()
                                .zip(request_layout.child_layout_ids.iter().copied())
                                .enumerate()
                            {
                                let segment = segments.segment(index, child.inner_id());
                                if request_layout
                                    .child_contained
                                    .get(index)
                                    .copied()
                                    .unwrap_or(false)
                                {
                                    child_reconciliation.push(ChildReconciliation::Contained);
                                    continue;
                                }
                                child_reconciliation.push(prepaint_reconciled_child(
                                    segment,
                                    child,
                                    child_layout_id,
                                    window,
                                    cx,
                                ));
                            }
                        })
                    };
                    match widened_mask {
                        Some(mask) => {
                            window.with_content_mask_unclamped(Some(mask), paint_children)
                        }
                        None => paint_children(window),
                    }

                    if let Some(listener) = self.prepaint_listener.as_ref() {
                        listener(children_bounds, window, cx);
                    }

                    hitbox
                },
            )
        };

        let hitbox = match layer_key {
            Some(key) => window.with_layer_hitbox_scope(key, bounds, prepaint),
            None => prepaint(window),
        };

        DivPrepaintState {
            buffer_mask,
            hitbox,
            child_reconciliation,
        }
    }

    #[stacksafe]
    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint_state: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let image_cache = self
            .image_cache
            .as_mut()
            .map(|provider| provider.provide(window, cx));

        let hitbox = prepaint_state.hitbox.clone();
        let buffer_mask = prepaint_state.buffer_mask;
        // Owned, not borrowed: `paint_reconciled_child`'s `Rebuilt` arm needs
        // to move each `ChildReconciliation`'s captured `diff_key` (a
        // `Box<dyn ReconcileKey>`, uncloneable by design) into the
        // `ElementInstance` it finally constructs. `prepaint` runs exactly
        // once before `paint` ever does, so nothing is lost by taking it here
        // — `DivPrepaintState` does not outlive this call.
        let child_reconciliation = mem::take(&mut prepaint_state.child_reconciliation);

        // A `.layer()` div paints inside its own retained layer, which may
        // decline to run this closure at all and composite last frame's
        // primitives instead. Everything below — including the interactivity
        // state and the children's paint — is then skipped, which is the point.
        let layer = self
            .interactivity
            .layer
            .filter(|_| global_id.is_some())
            .map(|policy| {
                (
                    policy,
                    self.interactivity.layer_content_key,
                    global_id.unwrap().clone(),
                )
            });

        window.with_image_cache(image_cache, |window| {
            let paint = move |this: &mut Self, window: &mut Window, cx: &mut App| {
                // Split out of `this` before the call below, so the closure
                // it takes can capture `children` (one field) by move without
                // needing `this` itself — which the call already borrows,
                // through `.interactivity`, for its own duration.
                let children = &mut this.children;
                this.interactivity.paint(
                    global_id,
                    inspector_id,
                    bounds,
                    hitbox.as_ref(),
                    window,
                    cx,
                    move |style, window, cx| {
                        // skip children
                        if style.display == Display::None {
                            return;
                        }

                        super::scroll_buffer::with_buffer_mask(window, buffer_mask, |window| {
                            for (child, reconciliation) in
                                children.iter_mut().zip(child_reconciliation)
                            {
                                paint_reconciled_child(child, reconciliation, window, cx);
                            }
                        });
                    },
                )
            };

            match layer {
                Some((policy, content_key, layer_id)) => {
                    window.with_retained_layer(
                        &layer_id,
                        bounds,
                        policy,
                        content_key,
                        cx,
                        |window, cx| paint(self, window, cx),
                    );
                }
                None => paint(self, window, cx),
            }
        });
    }

    fn on_frame(&mut self, geom: ElementGeometry, window: &mut Window, cx: &mut App) {
        let Some(callback) = self.on_frame.clone() else {
            return;
        };
        // Recorded before it is called, so the frame's effect list is in the
        // same order the effects ran in. A cached ancestor replaying next frame
        // re-invokes this recording, which is the only reason the callback is
        // `Rc` rather than owned.
        window.record_frame_effect(callback.clone(), geom);
        callback(geom, window, cx);

        // Deliberately no recursion into `children`. `Drawable::prepaint`
        // already calls `on_frame` on every element it walks, each with *its
        // own* resolved geometry. Recursing here called every descendant a
        // second time with this div's geometry, and — because the parent's
        // recursion runs after the child's own call — the wrong geometry landed
        // last. A viewport stashing `geom.bounds` ended up holding an
        // ancestor's bounds, which is the exact defect this channel exists to
        // close.
    }

    fn diff_key(&self, _window: &Window) -> Option<Box<dyn ReconcileKey>> {
        // `Element::diff_key` hands us `&Window` precisely so an element that
        // needs ambient context can read it — but resolving hover/focus/active
        // pseudo-state correctly means reproducing
        // `Interactivity::compute_style_internal`'s merge order exactly, and
        // getting that wrong silently is worse than not trying. A div whose
        // *authored* style is unchanged could still have a different
        // *resolved* style this frame purely because the pointer moved onto
        // or off of it — reconciliation must not miss that.
        //
        // Rather than duplicate that merge logic here (and risk it drifting
        // out of sync with the real one), a div with any pseudo-state-
        // conditional style opts out of reconciliation entirely: `None` here
        // means "always changed," exactly the default every element had
        // before this method existed. This is a disclosed, conservative
        // limitation of this phase, not a correctness compromise — divs with
        // static styling, which dominate any real layer's subtree, still
        // benefit fully.
        //
        // One with a transition can look different although its authored style
        // is the same, too.
        if self.interactivity.transition.is_some()
            || self.interactivity.hover_style.is_some()
            || self.interactivity.group_hover_style.is_some()
            || self.interactivity.active_style.is_some()
            || self.interactivity.group_active_style.is_some()
            || self.interactivity.focus_style.is_some()
            || self.interactivity.in_focus_style.is_some()
            || self.interactivity.focus_visible_style.is_some()
            || !self.interactivity.drag_over_styles.is_empty()
            || !self.interactivity.group_drag_over_styles.is_empty()
        {
            return None;
        }

        let children = self
            .children
            .iter()
            .map(|child| ChildFingerprint {
                id: child.inner_id(),
                diff_key: child.inner_diff_key(_window),
            })
            .collect();

        Some(Box::new(DivDiffKey {
            style: (*self.interactivity.base_style).clone(),
            children,
        }))
    }

    fn estimated_size(&self, window: &Window) -> Option<Size<Pixels>> {
        // What actually matters for containment is the axis the scroll
        // container accumulates along (see `scroll_buffer::estimate_offsets`)
        // — for a vertical list that's height, and it must be *exact*: a
        // wrong height is a real layout shift once the child is revealed.
        // Width has no bearing on which children are in range, so it's
        // treated more permissively: `w_full()` (`DefiniteLength::Fraction`)
        // resolves against the window's own viewport as a stand-in for "the
        // parent," which is exactly right for the common case (a scroller
        // filling its container's width) and only wrong when the immediate
        // parent is narrower — visually harmless either way, since a
        // contained child never paints; it only has to be *some* size Taffy
        // can lay siblings out against.
        let resolve = |length: Option<crate::Length>, parent: Pixels| match length {
            Some(crate::Length::Definite(def)) => {
                Some(def.to_pixels(crate::AbsoluteLength::Pixels(parent), window.rem_size()))
            }
            _ => None,
        };
        let width = resolve(
            self.interactivity.base_style.size.width,
            window.viewport_size().width,
        )?;
        // Height alone must be exact — see above — so it does not get the
        // viewport-width fallback's leniency: `Fraction` here would need the
        // *real* parent height, which is unknowable without doing the work
        // containment exists to skip, so it stays `None` rather than guess.
        let height = match self.interactivity.base_style.size.height {
            Some(crate::Length::Definite(crate::DefiniteLength::Absolute(abs))) => {
                abs.to_pixels(window.rem_size())
            }
            _ => return None,
        };
        Some(crate::size(width, height))
    }
}

/// One child's contribution to its parent's [`DivDiffKey`]: identity plus the
/// child's *own* fingerprint, so a content-only change several levels down a
/// static-shaped tree still surfaces at every ancestor that has to decide
/// whether it can skip its own `prepaint`/`paint`.
///
/// A fix for a real bug: the previous version of
/// this key recorded only `Option<ElementId>` per slot — identity and type,
/// never content. A `Div` with no id and static style, wrapping a `Text`
/// child whose *content* changed, compared equal against last frame and
/// skipped its whole subtree, replaying the stale text. See
/// `window.rs`'s `a_grandchild_content_change_is_not_missed` test.
struct ChildFingerprint {
    id: Option<ElementId>,
    diff_key: Option<Box<dyn ReconcileKey>>,
}

/// [`Div`]'s [`ReconcileKey`]: the authored style, plus each child's own
/// fingerprint (recursively — see [`ChildFingerprint`]).
///
/// This key has to answer "should *this* div, as a unit, be treated as
/// changed by whatever is looking it up" — and since a div's own rendered
/// output *is* its children's rendered output, that question cannot be
/// answered from the div's own style and child identities alone; it requires
/// knowing whether anything *inside* those children changed too. This is the
/// same reason `React.memo` compares props recursively rather than by
/// reference identity of the element itself — a parent's "nothing to redo"
/// claim is only sound if it is a claim about everything it contains, not
/// just about itself.
///
/// The recursive walk costs about what building this frame's `Description`
/// already costs — both walk the same tree, touching only plain fields, no
/// layout/prepaint/paint/shaping — which is the "genuinely cheap" work this
/// phase was never trying to skip (`instance.rs`'s module doc).
struct DivDiffKey {
    style: StyleRefinement,
    children: SmallVec<[ChildFingerprint; 4]>,
}

impl ReconcileKey for DivDiffKey {
    fn compare(&self, previous: &dyn ReconcileKey) -> Invalidation {
        let Some(previous) = previous.as_any().downcast_ref::<DivDiffKey>() else {
            return Invalidation::all();
        };

        let mut axes = classify_style_change(&self.style, &previous.style);

        if self.children.len() != previous.children.len() {
            // A structural change (insertion/removal) — no per-slot
            // comparison is meaningful, and every axis a child could have
            // affected must be assumed touched.
            return axes.union(Invalidation::all());
        }

        for (new_child, old_child) in self.children.iter().zip(previous.children.iter()) {
            if new_child.id != old_child.id {
                // A different identity/type at this slot — same "cannot
                // reuse across a type change" rule `ReconcileKey::compare`'s
                // own contract states; the mismatch is caught here rather
                // than via a failed downcast because the type only differs
                // one level down, invisible to *this* key's own downcast.
                axes |= Invalidation::all();
                continue;
            }
            match (&new_child.diff_key, &old_child.diff_key) {
                (Some(new_key), Some(old_key)) => {
                    axes |= new_key.compare(old_key.as_ref());
                }
                // Either side (or both) opted out of `diff_key` entirely —
                // most commonly `Img`, or a `Div`/`Svg` with pseudo-state
                // styling. Nothing proves this slot is unchanged, so assume
                // it is — the same conservative default `diff_key`'s own
                // `None` case establishes at the top level, just applied one
                // level down instead of only at the root of the comparison.
                _ => axes |= Invalidation::all(),
            }
        }

        axes
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Classify what changed between two [`StyleRefinement`]s into the axes it
/// affects, per the style-impact split in `docs/retained-layers.md` §2.4.
///
/// Checked uniformly against every field this function knows about, and — if
/// the two refinements differ but none of the checked groups caught it —
/// falls back to `Invalidation::all()` rather than silently under-invalidating.
/// This is the same "a miss becomes a rebuild, never wrong output" discipline
/// `Window::invalid_reuse_range` documents for exactly the same reason: a
/// hand-maintained field list is the kind of thing that quietly grows a gap
/// when a new style field is added elsewhere and this function isn't updated
/// to match.
pub(crate) fn classify_style_change(new: &StyleRefinement, old: &StyleRefinement) -> Invalidation {
    if new == old {
        return Invalidation::empty();
    }

    let mut axes = Invalidation::empty();

    let layout_changed = new.display != old.display
        || new.size != old.size
        || new.min_size != old.min_size
        || new.max_size != old.max_size
        || new.aspect_ratio != old.aspect_ratio
        || new.margin != old.margin
        || new.padding != old.padding
        || new.border_widths != old.border_widths
        || new.inset != old.inset
        || new.position != old.position
        || new.align_items != old.align_items
        || new.align_self != old.align_self
        || new.align_content != old.align_content
        || new.justify_content != old.justify_content
        || new.gap != old.gap
        || new.flex_direction != old.flex_direction
        || new.flex_wrap != old.flex_wrap
        || new.flex_basis != old.flex_basis
        || new.flex_grow != old.flex_grow
        || new.flex_shrink != old.flex_shrink
        || new.grid_cols != old.grid_cols
        || new.grid_rows != old.grid_rows
        || new.grid_location != old.grid_location
        // Font/line-height changes affect intrinsic text size, which affects
        // layout; color-only text changes are a harmless extra LAYOUT here.
        || new.text != old.text;
    if layout_changed {
        axes |= Invalidation::LAYOUT;
    }

    let display_changed = new.background != old.background
        || new.border_color != old.border_color
        || new.border_style != old.border_style
        || new.corner_radii != old.corner_radii
        || new.box_shadow != old.box_shadow
        || new.opacity != old.opacity
        || new.filter != old.filter
        || new.backdrop_filter != old.backdrop_filter
        || new.visibility != old.visibility
        || new.text != old.text;
    if display_changed {
        axes |= Invalidation::DISPLAY;
    }

    let hit_changed = new.mouse_cursor != old.mouse_cursor
        || new.overflow != old.overflow
        || new.scrollbar_width != old.scrollbar_width
        || new.allow_concurrent_scroll != old.allow_concurrent_scroll
        || new.restrict_scroll_to_axis != old.restrict_scroll_to_axis;
    if hit_changed {
        axes |= Invalidation::HIT;
    }

    if axes.is_empty() {
        // The refinements are unequal (checked above) but nothing this
        // function classifies caught it — e.g. the `cfg(debug_assertions)`
        // `debug`/`debug_below` fields, or a field added later and not yet
        // bucketed here. Never report "unchanged" for a style that isn't.
        axes = Invalidation::all();
    }
    axes
}

/// Warn, once per process, that a buffered scroll container (`.layer_keyed`
/// + non-zero `overdraw_margin` over a plain, non-virtualized div) has enough
/// real children that its refill cost is unbounded — see the call site's
/// comment and docs/scroll-free-by-default.md §0.-1.3. Debug builds only:
/// this is a development-time footgun diagnostic, not a runtime cost worth
/// paying in release.
#[cfg(debug_assertions)]
fn warn_unbounded_buffered_refill_once(child_count: usize) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_ok()
    {
        log::warn!(
            target: "scroll_buffer",
            "a buffered scroll container ({child_count} real children) refills by laying out \
             every child, not just the visible range — the overscroll buffer only makes shift \
             frames free for plain divs, not refills. For lists this large, use uniform_list, \
             virtual_list, or h_list instead, which synthesize only the visible range. See \
             docs/scroll-free-by-default.md §0.-1.3. (This warning prints once per process.)"
        );
    }
}

/// Prepaint one child of a `.layer()` subtree, reconciling against its
/// retained [`ElementInstance`] when eligible, and falling back to a normal
/// `child.prepaint` for every case reconciliation does not safely cover
/// (#92): outside any layer, `WGPUI_INSTANCES=0`, no `diff_key`, no retained
/// instance yet, or the retained one no longer matches.
///
/// Mirrors `AnyView::prepaint`'s own reuse-or-rebuild branch (`view.rs`) —
/// same shape, generalized from one retained slot per view to one per
/// `InstanceKey`, and gated by `diff_key` equality instead of `dirty_views`
/// membership.
fn prepaint_reconciled_child(
    segment: ElementId,
    child: &mut AnyElement,
    child_layout_id: LayoutId,
    window: &mut Window,
    cx: &mut App,
) -> ChildReconciliation {
    let Some(layer_key) = window.current_prepaint_layer() else {
        child.prepaint(window, cx);
        return ChildReconciliation::Untracked;
    };
    if !crate::instance::instances_enabled() {
        child.prepaint(window, cx);
        return ChildReconciliation::Untracked;
    }

    window.with_instance_slot(segment, |window| {
        let key = window.current_instance_key();
        // Bounds come from the already-computed Taffy layout — available
        // regardless of whether this child's own `prepaint` runs, since
        // `request_layout` (and therefore layout) always runs unconditionally
        // this phase (see `instance.rs`'s module doc, "What this phase does
        // not do").
        let bounds = window.layout_bounds(child_layout_id);
        let content_mask = window.content_mask();
        let new_diff_key = child.inner_diff_key(window);

        // Attributes *why* reuse was rejected, purely for the `instance:
        // rebuilt (*)` counters below — never consulted for the actual
        // decision, which stays the single `reusable` bool.
        enum RejectReason {
            NoRetainedInstance,
            DiffKeyChanged,
            BoundsOrMaskChanged,
            DependencyChanged,
            StaleRange,
        }

        let mut reject_reason = RejectReason::NoRetainedInstance;
        let reusable = new_diff_key.as_ref().and_then(|new_key| {
            // A window-scope refresh discards every record, as it does a cached
            // view's: what one holds (atlas tiles, theme colors) may be gone.
            if window.replay_invalidated() {
                return None;
            }
            let retained = window
                .layers
                .get(&layer_key)
                .and_then(|layer| layer.instances.get(&key))?;
            if new_key.compare(retained.diff_key.as_ref()) != Invalidation::empty() {
                reject_reason = RejectReason::DiffKeyChanged;
                return None;
            }
            // No partial-translate reuse in this phase — an exact match only,
            // same as `AnyViewState::cache_key.bounds`.
            if retained.bounds != bounds || retained.content_mask != content_mask {
                reject_reason = RejectReason::BoundsOrMaskChanged;
                return None;
            }
            if window.accessed_entity_invalidated(&retained.accessed_entities) {
                reject_reason = RejectReason::DependencyChanged;
                return None;
            }
            // Last frame must still hold this instance's ranges, and they are
            // bounds-checked the same way `AnyView::prepaint` checks a view's —
            // otherwise it is a rebuild, never a crash.
            let ranges = window
                .instance_ranges(layer_key, key)
                .filter(|(prepaint, paint)| window.invalid_reuse_range(prepaint, paint).is_none());
            if ranges.is_none() {
                reject_reason = RejectReason::StaleRange;
            }
            ranges.map(|ranges| (ranges, retained.items.clone()))
        });

        if let Some(((range, paint_range), items)) = reusable {
            crate::render_stats::count("instance: reused");
            let _t = crate::render_stats::scope_stats_only("instance: reuse");
            let prepaint_start = window.prepaint_index();
            window.reuse_prepaint(range.clone());
            // `on_frame` effects must keep firing every frame regardless of
            // reconciliation, for exactly the reason phase 3 introduced them —
            // see `Element::on_frame`'s doc comment. Not inside an isolated
            // view re-rendered in place: the walk that follows replays them.
            if !window.isolated_rerendering {
                window.replay_frame_effects(&range, cx);
            }
            let prepaint_end = window.prepaint_index();
            window.record_instance_prepaint(layer_key, key, prepaint_start..prepaint_end);
            return ChildReconciliation::Reused {
                layer: layer_key,
                key,
                items,
                paint_range,
            };
        }

        let Some(diff_key) = new_diff_key else {
            // This child's type opted out of `diff_key` entirely (returns
            // `None` unconditionally, e.g. `Img`, or conditionally, e.g. a
            // `Div` with hover styling). Nothing to retain; behave exactly as
            // every element did before this phase.
            child.prepaint(window, cx);
            return ChildReconciliation::Untracked;
        };

        crate::render_stats::count("instance: rebuilt");
        match reject_reason {
            RejectReason::NoRetainedInstance => {
                crate::render_stats::count("instance: rebuilt (first sight)")
            }
            RejectReason::DiffKeyChanged => {
                crate::render_stats::count("instance: rebuilt (diff_key changed)")
            }
            RejectReason::BoundsOrMaskChanged => {
                crate::render_stats::count("instance: rebuilt (bounds changed)")
            }
            RejectReason::DependencyChanged => {
                crate::render_stats::count("instance: rebuilt (dependency changed)")
            }
            RejectReason::StaleRange => {
                crate::render_stats::count("instance: rebuilt (stale range)")
            }
        }
        let _t = crate::render_stats::scope_stats_only("instance: rebuild");
        let prepaint_start = window.prepaint_index();
        let (_, accessed_entities) = cx.detect_accessed_entities(|cx| {
            child.prepaint(window, cx);
        });
        let prepaint_end = window.prepaint_index();
        window.record_instance_prepaint(layer_key, key, prepaint_start..prepaint_end);

        // Not written into `layer.instances` here — see `ChildReconciliation::Rebuilt`'s
        // doc comment for why that has to wait for `paint`.
        ChildReconciliation::Rebuilt {
            layer: layer_key,
            key,
            diff_key,
            bounds,
            content_mask,
            accessed_entities,
        }
    })
}

/// Paint one child of a `.layer()` subtree, acting on the reconciliation
/// decision `prepaint_reconciled_child` already made (#92). See
/// [`ChildReconciliation`]'s doc comment for why this does not — and must
/// not — decide again independently.
fn paint_reconciled_child(
    child: &mut AnyElement,
    reconciliation: ChildReconciliation,
    window: &mut Window,
    cx: &mut App,
) {
    match reconciliation {
        ChildReconciliation::Untracked => {
            child.paint(window, cx);
        }
        ChildReconciliation::Contained => {}
        ChildReconciliation::Reused {
            layer,
            key,
            items,
            paint_range,
        } => {
            crate::render_stats::count("instance: reused (paint)");
            let paint_start = window.paint_index();
            window.reuse_paint_except_scene(&paint_range);
            window.replay_instance_items(&items);
            let paint_end = window.paint_index();
            window.record_instance_paint(layer, key, paint_start..paint_end);
        }
        ChildReconciliation::Rebuilt {
            layer,
            key,
            diff_key,
            bounds,
            content_mask,
            accessed_entities,
        } => {
            let paint_start = window.paint_index();
            let items_start = window.captured_len();
            child.paint(window, cx);
            let paint_end = window.paint_index();
            let items_end = window.captured_len();
            let items = window.captured_slice(items_start..items_end);
            window.record_instance_paint(layer, key, paint_start..paint_end);

            // The `Layer` record is guaranteed to exist by now: this whole
            // child walk is nested inside the `record_layer` call that
            // creates it, at the latest moments ago, before `f` — the
            // closure this is nested inside — ran at all. See
            // `ChildReconciliation::Rebuilt`'s doc comment.
            if let Some(layer) = window.layers.get_mut(&layer) {
                layer.instances.insert(
                    key,
                    ElementInstance {
                        diff_key,
                        bounds,
                        content_mask,
                        items,
                        accessed_entities,
                    },
                );
            }
        }
    }
}

impl IntoElement for Div {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// The interactivity struct. Powers all of the general-purpose
/// interactivity in the `Div` element.
#[derive(Default)]
pub struct Interactivity {
    pub(crate) accessibility_role: crate::Role,
    pub(crate) accessible_properties: Option<Rc<native_accesskit::Node>>,
    pub(crate) accessible_action_listeners: Vec<(native_accesskit::Action, AccessibleActionListener)>,
    /// The element ID of the element. In id is required to support a stateful subset of the interactivity such as on_click.
    pub element_id: Option<ElementId>,
    /// Whether the element was clicked. This will only be present after layout.
    pub active: Option<bool>,
    /// Whether the element was hovered. This will only be present after paint if an hitbox
    /// was created for the interactive element.
    pub hovered: Option<bool>,
    pub(crate) tooltip_id: Option<TooltipId>,
    pub(crate) content_size: Size<Pixels>,
    pub(crate) key_context: Option<KeyContext>,
    pub(crate) focusable: bool,
    pub(crate) tracked_focus_handle: Option<FocusHandle>,
    pub(crate) tracked_scroll_handle: Option<ScrollHandle>,
    pub(crate) scroll_anchor: Option<ScrollAnchor>,
    pub(crate) scroll_offset: Option<Rc<RefCell<Point<Pixels>>>>,
    pub(crate) group: Option<SharedString>,
    /// The base style of the element, before any modifications are applied
    /// by focus, active, etc.
    pub base_style: Box<StyleRefinement>,
    pub(crate) focus_style: Option<Box<StyleRefinement>>,
    pub(crate) in_focus_style: Option<Box<StyleRefinement>>,
    pub(crate) focus_visible_style: Option<Box<StyleRefinement>>,
    pub(crate) hover_style: Option<Box<StyleRefinement>>,
    pub(crate) group_hover_style: Option<GroupStyle>,
    pub(crate) group_drag_over_styles: Vec<(TypeId, GroupStyle)>,
    pub(crate) active_style: Option<Box<StyleRefinement>>,
    pub(crate) group_active_style: Option<GroupStyle>,
    pub(crate) transition: Option<Animation>,
    pub(crate) drag_over_styles: Vec<(
        TypeId,
        Box<dyn Fn(&dyn Any, &mut Window, &mut App) -> StyleRefinement>,
    )>,
    pub(crate) drag_hover_listeners: Vec<(TypeId, Box<dyn Fn(&bool, &mut Window, &mut App)>)>,
    pub(crate) mouse_enter_listeners: Vec<Box<dyn Fn(&mut Window, &mut App)>>,
    pub(crate) mouse_leave_listeners: Vec<Box<dyn Fn(&mut Window, &mut App)>>,
    pub(crate) mouse_down_listeners: Vec<MouseDownListener>,
    pub(crate) mouse_up_listeners: Vec<MouseUpListener>,
    pub(crate) mouse_move_listeners: Vec<MouseMoveListener>,
    pub(crate) scroll_wheel_listeners: Vec<ScrollWheelListener>,
    pub(crate) key_down_listeners: Vec<KeyDownListener>,
    pub(crate) key_up_listeners: Vec<KeyUpListener>,
    pub(crate) modifiers_changed_listeners: Vec<ModifiersChangedListener>,
    pub(crate) action_listeners: Vec<(TypeId, u64, ActionListener)>,
    pub(crate) drop_listeners: Vec<(TypeId, DropListener)>,
    pub(crate) can_drop_predicate: Option<CanDropPredicate>,
    pub(crate) click_listeners: Vec<ClickListener>,
    pub(crate) drag_listener: Option<(Arc<dyn Any>, DragListener)>,
    pub(crate) hover_listener: Option<Box<dyn Fn(&bool, &mut Window, &mut App)>>,
    pub(crate) tooltip_builder: Option<TooltipBuilder>,
    pub(crate) window_control: Option<WindowControlArea>,
    pub(crate) hitbox_behavior: HitboxBehavior,
    /// Set by [`StatefulInteractiveElement::layer`]. `Some` makes this element
    /// a retained layer rooted at its [`GlobalElementId`].
    pub(crate) layer: Option<LayerPolicy>,
    /// Set by [`StatefulInteractiveElement::layer_keyed`]. A hash of what the
    /// layer's content is a function of, which lets it composite across a
    /// notify to its view.
    pub(crate) layer_content_key: Option<u64>,
    pub(crate) tab_index: Option<isize>,
    pub(crate) tab_group: bool,
    pub(crate) tab_stop: bool,

    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) source_location: Option<&'static core::panic::Location<'static>>,

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) debug_selector: Option<String>,
}

impl Interactivity {
    /// Layout this element according to this interactivity state's configured styles
    pub fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(Style, &mut Window, &mut App) -> LayoutId,
    ) -> LayoutId {
        #[cfg(any(feature = "inspector", debug_assertions))]
        window.with_inspector_state(
            _inspector_id,
            cx,
            |inspector_state: &mut Option<DivInspectorState>, _window| {
                if let Some(inspector_state) = inspector_state {
                    self.base_style = inspector_state.base_style.clone();
                } else {
                    *inspector_state = Some(DivInspectorState {
                        base_style: self.base_style.clone(),
                        bounds: Default::default(),
                        content_size: Default::default(),
                    })
                }
            },
        );

        window.with_optional_element_state::<InteractiveElementState, _>(
            global_id,
            |element_state, window| {
                let mut element_state =
                    element_state.map(|element_state| element_state.unwrap_or_default());

                if let Some(element_state) = element_state.as_ref()
                    && cx.has_active_drag()
                {
                    if let Some(pending_mouse_down) = element_state.pending_mouse_down.as_ref() {
                        *pending_mouse_down.borrow_mut() = None;
                    }
                    if let Some(clicked_state) = element_state.clicked_state.as_ref() {
                        *clicked_state.borrow_mut() = ElementClickedState::default();
                    }
                }

                // Ensure we store a focus handle in our element state if we're focusable.
                // If there's an explicit focus handle we're tracking, use that. Otherwise
                // create a new handle and store it in the element state, which lives for as
                // as frames contain an element with this id.
                if self.focusable
                    && self.tracked_focus_handle.is_none()
                    && let Some(element_state) = element_state.as_mut()
                {
                    let mut handle = element_state
                        .focus_handle
                        .get_or_insert_with(|| cx.focus_handle())
                        .clone()
                        .tab_stop(self.tab_stop);

                    if let Some(index) = self.tab_index {
                        handle = handle.tab_index(index);
                    }

                    self.tracked_focus_handle = Some(handle);
                }

                if let Some(scroll_handle) = self.tracked_scroll_handle.as_ref() {
                    self.scroll_offset = Some(scroll_handle.0.borrow().offset.clone());
                } else if (self.base_style.overflow.x == Some(Overflow::Scroll)
                    || self.base_style.overflow.y == Some(Overflow::Scroll))
                    && let Some(element_state) = element_state.as_mut()
                {
                    self.scroll_offset = Some(
                        element_state
                            .scroll_offset
                            .get_or_insert_with(Rc::default)
                            .clone(),
                    );
                }

                let style = self.compute_style_internal(None, element_state.as_mut(), window, cx);
                let layout_id = f(style, window, cx);
                (layout_id, element_state)
            },
        )
    }

    /// Commit the bounds of this element according to this interactivity state's configured styles.
    pub fn prepaint<R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        content_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, Point<Pixels>, Option<Hitbox>, &mut Window, &mut App) -> R,
    ) -> R {
        self.content_size = content_size;

        #[cfg(any(feature = "inspector", debug_assertions))]
        window.with_inspector_state(
            _inspector_id,
            cx,
            |inspector_state: &mut Option<DivInspectorState>, _window| {
                if let Some(inspector_state) = inspector_state {
                    inspector_state.bounds = bounds;
                    inspector_state.content_size = content_size;
                }
            },
        );

        if let Some(focus_handle) = self.tracked_focus_handle.as_ref() {
            window.set_focus_handle(focus_handle, cx);
        }
        window.with_optional_element_state::<InteractiveElementState, _>(
            global_id,
            |element_state, window| {
                let mut element_state =
                    element_state.map(|element_state| element_state.unwrap_or_default());
                let style = self.compute_style_internal(None, element_state.as_mut(), window, cx);

                if let Some(element_state) = element_state.as_mut() {
                    if let Some(clicked_state) = element_state.clicked_state.as_ref() {
                        let clicked_state = clicked_state.borrow();
                        self.active = Some(clicked_state.element);
                    }
                    if let Some(active_tooltip) = element_state.active_tooltip.as_ref() {
                        if self.tooltip_builder.is_some() {
                            self.tooltip_id = set_tooltip_on_window(active_tooltip, window);
                        } else {
                            // If there is no longer a tooltip builder, remove the active tooltip.
                            element_state.active_tooltip.take();
                        }
                    }
                }

                window.with_text_style(style.text_style().cloned(), |window| {
                    // An overscroll-buffer layer (#96) widens its own overflow
                    // clip by the policy margin, so content painted into the
                    // buffer — a list's offscreen rows — survives to the
                    // texture instead of being clipped at the viewport edge.
                    // The composite clips back to the visible rect, so the
                    // margin never paints outside the layer.
                    //
                    // This mask is still *intersected* with the ambient one
                    // (the ordinary `with_content_mask`, not the unclamped
                    // variant) — deliberately so: `prepare_scroll_buffer`
                    // (called from `Div::prepaint`'s own closure, further
                    // down `f`) reads `self.content_mask()` to build the
                    // cache key its shift-vs-refill prediction compares
                    // against the layer's *stored* cache key, computed by an
                    // ancestor before this div's own prepaint ever ran — an
                    // unclamped mask here would make that comparison see a
                    // wider mask than the stored key expects and permanently
                    // mismatch, turning every shift frame into a spurious
                    // refill. The real, unclamped widening that lets margin
                    // rows survive `Scene::insert_primitive`'s clip has to
                    // wait until *after* that read, scoped to just the child
                    // loop — see `Div::prepaint`'s own buffered-frame
                    // handling.
                    let overflow_mask =
                        style
                            .overflow_mask(bounds, window.rem_size())
                            .map(|mut mask| {
                                if let Some(policy) = self.layer
                                    && policy.buffers_scroll()
                                {
                                    mask.bounds = crate::layer::inflate_bounds(
                                        mask.bounds,
                                        policy.overdraw_margin,
                                    );
                                }
                                mask
                            });
                    window.with_content_mask(overflow_mask, |window| {
                        let hitbox = if self.should_insert_hitbox(&style, window, cx) {
                            Some(window.insert_hitbox(bounds, self.hitbox_behavior))
                        } else {
                            None
                        };

                        let scroll_offset = self.clamp_scroll_position(bounds, &style, window, cx);
                        let result = f(&style, scroll_offset, hitbox, window, cx);
                        (result, element_state)
                    })
                })
            },
        )
    }

    fn should_insert_hitbox(&self, style: &Style, window: &Window, cx: &App) -> bool {
        self.hitbox_behavior != HitboxBehavior::Normal
            || self.window_control.is_some()
            || style.mouse_cursor.is_some()
            || self.group.is_some()
            || self.scroll_offset.is_some()
            || self.tracked_focus_handle.is_some()
            || self.hover_style.is_some()
            || self.group_hover_style.is_some()
            || self.hover_listener.is_some()
            || !self.drag_hover_listeners.is_empty()
            || !self.mouse_enter_listeners.is_empty()
            || !self.mouse_leave_listeners.is_empty()
            || !self.mouse_up_listeners.is_empty()
            || !self.mouse_down_listeners.is_empty()
            || !self.mouse_move_listeners.is_empty()
            || self.accessibility_role != crate::Role::None
            || !self.click_listeners.is_empty()
            || !self.scroll_wheel_listeners.is_empty()
            || self.drag_listener.is_some()
            || !self.drop_listeners.is_empty()
            || self.tooltip_builder.is_some()
            || window.is_inspector_picking(cx)
    }

    fn clamp_scroll_position(
        &self,
        bounds: Bounds<Pixels>,
        style: &Style,
        window: &mut Window,
        _cx: &mut App,
    ) -> Point<Pixels> {
        fn round_to_two_decimals(pixels: Pixels) -> Pixels {
            const ROUNDING_FACTOR: f32 = 100.0;
            (pixels * ROUNDING_FACTOR).round() / ROUNDING_FACTOR
        }

        if let Some(scroll_offset) = self.scroll_offset.as_ref() {
            let mut scroll_to_bottom = false;
            let mut tracked_scroll_handle = self
                .tracked_scroll_handle
                .as_ref()
                .map(|handle| handle.0.borrow_mut());
            if let Some(mut scroll_handle_state) = tracked_scroll_handle.as_deref_mut() {
                scroll_handle_state.overflow = style.overflow;
                scroll_to_bottom = mem::take(&mut scroll_handle_state.scroll_to_bottom);
            }

            let rem_size = window.rem_size();
            let padding = style.padding.to_pixels(bounds.size.into(), rem_size);
            let padding_size = size(padding.left + padding.right, padding.top + padding.bottom);
            // The floating point values produced by Taffy and ours often vary
            // slightly after ~5 decimal places. This can lead to cases where after
            // subtracting these, the container becomes scrollable for less than
            // 0.00000x pixels. As we generally don't benefit from a precision that
            // high for the maximum scroll, we round the scroll max to 2 decimal
            // places here.
            let padded_content_size = self.content_size + padding_size;
            let scroll_max = (padded_content_size - bounds.size)
                .map(round_to_two_decimals)
                .max(&Default::default());
            // Clamp scroll offset in case scroll max is smaller now (e.g., if children
            // were removed or the bounds became larger).
            let mut scroll_offset = scroll_offset.borrow_mut();

            scroll_offset.x = scroll_offset.x.clamp(-scroll_max.width, px(0.));
            if scroll_to_bottom {
                scroll_offset.y = -scroll_max.height;
            } else {
                scroll_offset.y = scroll_offset.y.clamp(-scroll_max.height, px(0.));
            }

            if let Some(mut scroll_handle_state) = tracked_scroll_handle {
                scroll_handle_state.max_offset = scroll_max;
                scroll_handle_state.bounds = bounds;
            }

            *scroll_offset
        } else {
            Point::default()
        }
    }

    /// Paint this element according to this interactivity state's configured styles
    /// and bind the element's mouse and keyboard events.
    ///
    /// content_size is the size of the content of the element, which may be larger than the
    /// element's bounds if the element is scrollable.
    ///
    /// the final computed style will be passed to the provided function, along
    /// with the current scroll offset
    pub fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, &mut Window, &mut App),
    ) {
        self.hovered = hitbox.map(|hitbox| hitbox.is_hovered(window));
        window.with_optional_element_state::<InteractiveElementState, _>(
            global_id,
            |element_state, window| {
                let mut element_state =
                    element_state.map(|element_state| element_state.unwrap_or_default());

                let mut style =
                    self.compute_style_internal(hitbox, element_state.as_mut(), window, cx);
                if let Some(element_state) = element_state.as_mut() {
                    match self.transition.as_ref() {
                        Some(animation) => {
                            let changing = StyleTransition::advance(
                                &mut element_state.transition,
                                &mut style,
                                animation,
                                Instant::now(),
                                bounds.intersects(&window.content_mask().bounds),
                            );
                            if changing {
                                window.request_animation_frame();
                            }
                        }
                        None => element_state.transition = None,
                    }
                }

                // Phase 5 (issue #61): record this element's final, hover/
                // focus/drag-inclusive resolved style for an in-progress
                // UI-tree capture, if one is armed and this element has a
                // stable id to join it onto. A no-op when no capture is
                // recording -- see `flamegraph_ui_capture::record_element_style`.
                #[cfg(feature = "flamegraph")]
                crate::record_element_style(global_id, &style);

                #[cfg(any(feature = "test-support", test))]
                if let Some(debug_selector) = &self.debug_selector {
                    window
                        .next_frame
                        .debug_bounds
                        .push((debug_selector.clone(), bounds));
                }

                self.paint_hover_group_handler(window, cx);

                // Element paint registers the control before its final style is resolved.
                if style.visibility == Visibility::Hidden || style.display == Display::None {
                    window
                        .next_frame
                        .accessible_controls
                        .pop_if(|control| Some(&control.element) == global_id);
                }
                if style.visibility == Visibility::Hidden {
                    return ((), element_state);
                }

                if let Some(control) = window.next_frame.accessible_controls.last_mut()
                    && Some(&control.element) == global_id
                {
                    control.properties = self.accessible_properties.clone();
                    control.focus = self.tracked_focus_handle.clone();
                    control.listeners = self.click_listeners.clone();
                    control.action_listeners = mem::take(&mut self.accessible_action_listeners);
                }

                let mut tab_group = None;
                if self.tab_group {
                    tab_group = self.tab_index;
                }
                if let Some(focus_handle) = &self.tracked_focus_handle {
                    window.next_frame.tab_stops.insert(focus_handle);
                }

                window.with_element_opacity(style.opacity, |window| {
                    style.paint(bounds, window, cx, |window: &mut Window, cx: &mut App| {
                        window.with_text_style(style.text_style().cloned(), |window| {
                            window.with_content_mask(
                                style.overflow_mask(bounds, window.rem_size()),
                                |window| {
                                    window.with_tab_group(tab_group, |window| {
                                        if let Some(hitbox) = hitbox {
                                            #[cfg(debug_assertions)]
                                            self.paint_debug_info(
                                                global_id, hitbox, &style, window, cx,
                                            );

                                            if let Some(drag) = cx.active_drag.as_ref() {
                                                if let Some(mouse_cursor) = drag.cursor_style {
                                                    window.set_window_cursor_style(mouse_cursor);
                                                }
                                            } else {
                                                if let Some(mouse_cursor) = style.mouse_cursor {
                                                    window.set_cursor_style(mouse_cursor, hitbox);
                                                }
                                            }

                                            if let Some(group) = self.group.clone() {
                                                GroupHitboxes::push(group, hitbox.id, cx);
                                            }

                                            if let Some(area) = self.window_control {
                                                window.insert_window_control_hitbox(
                                                    area,
                                                    hitbox.clone(),
                                                );
                                            }

                                            self.paint_mouse_listeners(
                                                hitbox,
                                                element_state.as_mut(),
                                                window,
                                                cx,
                                            );
                                            self.paint_scroll_listener(hitbox, &style, window, cx);
                                        }

                                        self.paint_keyboard_listeners(window, cx);
                                        f(&style, window, cx);

                                        if let Some(_hitbox) = hitbox {
                                            #[cfg(any(feature = "inspector", debug_assertions))]
                                            window.insert_inspector_hitbox(
                                                _hitbox.id,
                                                _inspector_id,
                                                cx,
                                            );

                                            if let Some(group) = self.group.as_ref() {
                                                GroupHitboxes::pop(group, cx);
                                            }
                                        }
                                    })
                                },
                            );
                        });
                    });
                });

                ((), element_state)
            },
        );
    }

    #[cfg(debug_assertions)]
    fn paint_debug_info(
        &self,
        global_id: Option<&GlobalElementId>,
        hitbox: &Hitbox,
        style: &Style,
        window: &mut Window,
        cx: &mut App,
    ) {
        use crate::{BorderStyle, TextAlign};

        if global_id.is_some()
            && (style.debug || style.debug_below || cx.has_global::<crate::DebugBelow>())
            && hitbox.is_hovered(window)
        {
            const FONT_SIZE: crate::Pixels = crate::Pixels(10.);
            let element_id = format!("{:?}", global_id.unwrap());
            let str_len = element_id.len();

            let render_debug_text = |window: &mut Window| {
                if let Some(text) = window
                    .text_system()
                    .shape_text(
                        element_id.into(),
                        FONT_SIZE,
                        &[window.text_style().to_run(str_len)],
                        None,
                        None,
                    )
                    .ok()
                    .and_then(|mut text| text.pop())
                {
                    text.paint(hitbox.origin, FONT_SIZE, TextAlign::Left, None, window, cx)
                        .ok();

                    let text_bounds = crate::Bounds {
                        origin: hitbox.origin,
                        size: text.size(FONT_SIZE),
                    };
                    if self.source_location.is_some()
                        && text_bounds.contains(&window.mouse_position())
                        && window.modifiers().secondary()
                    {
                        let secondary_held = window.modifiers().secondary();
                        window.on_key_event({
                            move |e: &crate::ModifiersChangedEvent, _phase, window, _cx| {
                                if e.modifiers.secondary() != secondary_held
                                    && text_bounds.contains(&window.mouse_position())
                                {
                                    window.refresh();
                                }
                            }
                        });

                        let was_hovered = hitbox.is_hovered(window);
                        let current_view = window.current_view();
                        window.on_mouse_event({
                            let hitbox = hitbox.clone();
                            move |_: &MouseMoveEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture {
                                    let hovered = hitbox.is_hovered(window);
                                    if hovered != was_hovered {
                                        cx.notify(current_view)
                                    }
                                }
                            }
                        });

                        window.on_mouse_event({
                            let hitbox = hitbox.clone();
                            let location = self.source_location.unwrap();
                            move |e: &crate::MouseDownEvent, phase, window, cx| {
                                if text_bounds.contains(&e.position)
                                    && phase.capture()
                                    && hitbox.is_hovered(window)
                                {
                                    cx.stop_propagation();
                                    let Ok(dir) = std::env::current_dir() else {
                                        return;
                                    };

                                    eprintln!(
                                        "This element was created at:\n{}:{}:{}",
                                        dir.join(location.file()).to_string_lossy(),
                                        location.line(),
                                        location.column()
                                    );
                                }
                            }
                        });
                        window.paint_quad(crate::outline(
                            crate::Bounds {
                                origin: hitbox.origin
                                    + crate::point(crate::px(0.), FONT_SIZE - px(2.)),
                                size: crate::Size {
                                    width: text_bounds.size.width,
                                    height: crate::px(1.),
                                },
                            },
                            crate::red(),
                            BorderStyle::default(),
                        ))
                    }
                }
            };

            window.with_text_style(
                Some(crate::TextStyleRefinement {
                    color: Some(crate::red().into()),
                    line_height: Some(FONT_SIZE.into()),
                    background_color: Some(crate::white()),
                    ..Default::default()
                }),
                render_debug_text,
            )
        }
    }

    fn paint_mouse_listeners(
        &mut self,
        hitbox: &Hitbox,
        element_state: Option<&mut InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let is_focused = self
            .tracked_focus_handle
            .as_ref()
            .map(|handle| handle.is_focused(window))
            .unwrap_or(false);

        // If this element can be focused, register a mouse down listener
        // that will automatically transfer focus when hitting the element.
        // This behavior can be suppressed by using `cx.prevent_default()`.
        if let Some(focus_handle) = self.tracked_focus_handle.clone() {
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && hitbox.is_hovered(window)
                    && !window.default_prevented()
                {
                    window.focus(&focus_handle, cx);
                    // If there is a parent that is also focusable, prevent it
                    // from transferring focus because we already did so.
                    window.prevent_default();
                }
            });
        }

        for listener in self.mouse_down_listeners.drain(..) {
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                listener(event, phase, &hitbox, window, cx);
            })
        }

        for listener in self.mouse_up_listeners.drain(..) {
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                listener(event, phase, &hitbox, window, cx);
            })
        }

        for listener in self.mouse_move_listeners.drain(..) {
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                listener(event, phase, &hitbox, window, cx);
            })
        }

        for (index, listener) in self.scroll_wheel_listeners.drain(..).enumerate() {
            let hitbox = hitbox.clone();
            window.on_element_scroll_event(index, move |event, phase, window, cx| {
                listener(event, phase, &hitbox, window, cx);
            })
        }

        if self.hover_style.is_some()
            || self.base_style.mouse_cursor.is_some()
            || cx.active_drag.is_some() && !self.drag_over_styles.is_empty()
        {
            let hitbox = hitbox.clone();
            let was_hovered = hitbox.is_hovered(window);
            let current_view = window.current_view();
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                let hovered = hitbox.is_hovered(window);
                if phase == DispatchPhase::Capture && hovered != was_hovered {
                    cx.notify(current_view);
                }
            });
        }
        let drag_cursor_style = self.base_style.as_ref().mouse_cursor;

        let mut drag_listener = mem::take(&mut self.drag_listener);
        let drop_listeners = mem::take(&mut self.drop_listeners);
        let click_listeners = mem::take(&mut self.click_listeners);
        let can_drop_predicate = mem::take(&mut self.can_drop_predicate);

        if !drop_listeners.is_empty() {
            let hitbox = hitbox.clone();
            window.on_mouse_event({
                move |_: &MouseUpEvent, phase, window, cx| {
                    if let Some(drag) = &cx.active_drag
                        && phase == DispatchPhase::Bubble
                        && hitbox.is_hovered(window)
                    {
                        let drag_state_type = drag.value.as_ref().type_id();
                        for (drop_state_type, listener) in &drop_listeners {
                            if *drop_state_type == drag_state_type {
                                let drag = cx
                                    .active_drag
                                    .take()
                                    .expect("checked for type drag state type above");

                                let mut can_drop = true;
                                if let Some(predicate) = &can_drop_predicate {
                                    can_drop = predicate(drag.value.as_ref(), window, cx);
                                }

                                if can_drop {
                                    listener(drag.value.as_ref(), window, cx);
                                    window.refresh();
                                    cx.stop_propagation();
                                }
                            }
                        }
                    }
                }
            });
        }

        for (drag_type_id, listener) in self.drag_hover_listeners.drain(..) {
            let hitbox = hitbox.clone();
            let state: Rc<RefCell<std::collections::HashMap<TypeId, bool>>> =
                Rc::new(RefCell::new(std::collections::HashMap::new()));
            let initial = hitbox.is_hovered(window);
            state.borrow_mut().insert(drag_type_id, initial);
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let Some(active_drag) = &cx.active_drag else {
                    return;
                };
                if active_drag.value.as_ref().type_id() != drag_type_id {
                    return;
                }
                let is_hovered = hitbox.is_hovered(window);
                let mut s = state.borrow_mut();
                let was_hovered = s.entry(drag_type_id).or_insert(false);
                if is_hovered != *was_hovered {
                    *was_hovered = is_hovered;
                    drop(s);
                    listener(&is_hovered, window, cx);
                }
            });
        }

        if !self.mouse_enter_listeners.is_empty() || !self.mouse_leave_listeners.is_empty() {
            let enter_listeners = mem::take(&mut self.mouse_enter_listeners);
            let leave_listeners = mem::take(&mut self.mouse_leave_listeners);
            let hitbox = hitbox.clone();
            let state: Rc<RefCell<bool>> = Rc::new(RefCell::new(hitbox.is_hovered(window)));
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let is_hovered = hitbox.is_hovered(window);
                let mut s = state.borrow_mut();
                if is_hovered != *s {
                    *s = is_hovered;
                    drop(s);
                    if is_hovered {
                        for listener in &enter_listeners {
                            listener(window, cx);
                        }
                    } else {
                        for listener in &leave_listeners {
                            listener(window, cx);
                        }
                    }
                }
            });
        }

        if let Some(element_state) = element_state {
            if !click_listeners.is_empty() || drag_listener.is_some() {
                let pending_mouse_down = element_state
                    .pending_mouse_down
                    .get_or_insert_with(Default::default)
                    .clone();

                let clicked_state = element_state
                    .clicked_state
                    .get_or_insert_with(Default::default)
                    .clone();
                // A press and a release change only this element's pending
                // click, which its own view may show (an `:active` style is
                // handled the same way below). Repaint that view, not the
                // window: `Window::refresh` here rebuilt every cached view in
                // the window twice per click.
                let owner_view = window.current_view();

                window.on_mouse_event({
                    let pending_mouse_down = pending_mouse_down.clone();
                    let hitbox = hitbox.clone();
                    move |event: &MouseDownEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble
                            && event.button == MouseButton::Left
                            && hitbox.is_hovered(window)
                        {
                            *pending_mouse_down.borrow_mut() = Some(event.clone());
                            cx.notify(owner_view);
                        }
                    }
                });

                window.on_mouse_event({
                    let pending_mouse_down = pending_mouse_down.clone();
                    let hitbox = hitbox.clone();
                    move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            return;
                        }

                        let mut pending_mouse_down = pending_mouse_down.borrow_mut();
                        if let Some(mouse_down) = pending_mouse_down.clone()
                            && !cx.has_active_drag()
                            && (event.position - mouse_down.position).magnitude() > DRAG_THRESHOLD
                            && let Some((drag_value, drag_listener)) = drag_listener.take()
                        {
                            *clicked_state.borrow_mut() = ElementClickedState::default();
                            let cursor_offset = event.position - hitbox.origin;
                            let drag =
                                (drag_listener)(drag_value.as_ref(), cursor_offset, window, cx);
                            cx.active_drag = Some(AnyDrag {
                                view: drag,
                                value: drag_value,
                                cursor_offset,
                                cursor_style: drag_cursor_style,
                                source_window: Some(window.window_handle()),
                            });
                            pending_mouse_down.take();
                            window.refresh();
                            cx.stop_propagation();
                        }
                    }
                });

                if is_focused {
                    // Press enter, space to trigger click, when the element is focused.
                    window.on_key_event({
                        let click_listeners = click_listeners.clone();
                        let hitbox = hitbox.clone();
                        move |event: &KeyUpEvent, phase, window, cx| {
                            if phase.bubble() && !window.default_prevented() {
                                let stroke = &event.keystroke;
                                let keyboard_button = if stroke.key.eq("enter") {
                                    Some(KeyboardButton::Enter)
                                } else if stroke.key.eq("space") {
                                    Some(KeyboardButton::Space)
                                } else {
                                    None
                                };

                                if let Some(button) = keyboard_button
                                    && !stroke.modifiers.modified()
                                {
                                    let click_event = ClickEvent::Keyboard(KeyboardClickEvent {
                                        button,
                                        bounds: hitbox.bounds,
                                    });

                                    for listener in &click_listeners {
                                        listener(&click_event, window, cx);
                                    }
                                }
                            }
                        }
                    });
                }

                window.on_mouse_event({
                    let mut captured_mouse_down = None;
                    let hitbox = hitbox.clone();
                    move |event: &MouseUpEvent, phase, window, cx| match phase {
                        // Clear the pending mouse down during the capture phase,
                        // so that it happens even if another event handler stops
                        // propagation.
                        DispatchPhase::Capture => {
                            // Stopped bubbling can leave a press from a previous release.
                            captured_mouse_down = None;
                            let mut pending_mouse_down = pending_mouse_down.borrow_mut();
                            if pending_mouse_down.is_some() && hitbox.is_hovered(window) {
                                captured_mouse_down = pending_mouse_down.take();
                                cx.notify(owner_view);
                            } else if pending_mouse_down.is_some() {
                                // Clear the pending mouse down event (without firing click handlers)
                                // if the hitbox is not being hovered.
                                // This avoids dragging elements that changed their position
                                // immediately after being clicked.
                                // See https://github.com/zed-industries/zed/issues/24600 for more details
                                pending_mouse_down.take();
                                cx.notify(owner_view);
                            }
                        }
                        // Fire click handlers during the bubble phase.
                        DispatchPhase::Bubble => {
                            if let Some(mouse_down) = captured_mouse_down.take() {
                                let mouse_click = ClickEvent::Mouse(MouseClickEvent {
                                    down: mouse_down,
                                    up: event.clone(),
                                });
                                for listener in &click_listeners {
                                    listener(&mouse_click, window, cx);
                                }
                            }
                        }
                    }
                });
            }

            if let Some(hover_listener) = self.hover_listener.take() {
                let hitbox = hitbox.clone();
                let was_hovered = element_state
                    .hover_state
                    .get_or_insert_with(Default::default)
                    .clone();
                let has_mouse_down = element_state
                    .pending_mouse_down
                    .get_or_insert_with(Default::default)
                    .clone();

                window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let is_hovered = has_mouse_down.borrow().is_none()
                        && !cx.has_active_drag()
                        && hitbox.is_hovered(window);
                    let mut was_hovered = was_hovered.borrow_mut();

                    if is_hovered != *was_hovered {
                        *was_hovered = is_hovered;
                        drop(was_hovered);

                        hover_listener(&is_hovered, window, cx);
                    }
                });
            }

            if let Some(tooltip_builder) = self.tooltip_builder.take() {
                let active_tooltip = element_state
                    .active_tooltip
                    .get_or_insert_with(Default::default)
                    .clone();
                let pending_mouse_down = element_state
                    .pending_mouse_down
                    .get_or_insert_with(Default::default)
                    .clone();

                let tooltip_is_hoverable = tooltip_builder.hoverable;
                let build_tooltip = Rc::new(move |window: &mut Window, cx: &mut App| {
                    Some(((tooltip_builder.build)(window, cx), tooltip_is_hoverable))
                });
                let check_is_hovered_during_prepaint = Rc::new({
                    let pending_mouse_down = pending_mouse_down.clone();
                    let hitbox = hitbox.clone();
                    move |window: &Window| {
                        pending_mouse_down.borrow().is_none()
                            && window.is_hovered_in_next_frame(&hitbox)
                    }
                });
                let check_is_hovered = Rc::new({
                    let hitbox = hitbox.clone();
                    move |window: &Window| {
                        pending_mouse_down.borrow().is_none() && hitbox.is_hovered(window)
                    }
                });
                register_tooltip_mouse_handlers(
                    &active_tooltip,
                    self.tooltip_id,
                    build_tooltip,
                    check_is_hovered,
                    check_is_hovered_during_prepaint,
                    window,
                );
            }

            let active_state = element_state
                .clicked_state
                .get_or_insert_with(Default::default)
                .clone();
            // The pressed/released `:active` style is read by this element's own
            // view, so only that view needs to repaint. `window.refresh()` here
            // discarded every cached view in the window on each press and each
            // release of any element with an active style (a ~10-19 ms rebuild
            // of the whole editor, twice per click).
            let owner_view = window.current_view();
            if active_state.borrow().is_clicked() {
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _window, cx| {
                    if phase == DispatchPhase::Capture {
                        *active_state.borrow_mut() = ElementClickedState::default();
                        cx.notify(owner_view);
                    }
                });
            } else {
                let active_group_hitbox = self
                    .group_active_style
                    .as_ref()
                    .and_then(|group_active| GroupHitboxes::get(&group_active.group, cx));
                let hitbox = hitbox.clone();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && !window.default_prevented() {
                        let group_hovered = active_group_hitbox
                            .is_some_and(|group_hitbox_id| group_hitbox_id.is_hovered(window));
                        let element_hovered = hitbox.is_hovered(window);
                        if group_hovered || element_hovered {
                            *active_state.borrow_mut() = ElementClickedState {
                                group: group_hovered,
                                element: element_hovered,
                            };
                            cx.notify(owner_view);
                        }
                    }
                });
            }
        }
    }

    fn paint_keyboard_listeners(&mut self, window: &mut Window, _cx: &mut App) {
        let key_down_listeners = mem::take(&mut self.key_down_listeners);
        let key_up_listeners = mem::take(&mut self.key_up_listeners);
        let modifiers_changed_listeners = mem::take(&mut self.modifiers_changed_listeners);
        let action_listeners = mem::take(&mut self.action_listeners);
        if let Some(context) = self.key_context.clone() {
            window.set_key_context(context);
        }

        for listener in key_down_listeners {
            window.on_key_event(move |event: &KeyDownEvent, phase, window, cx| {
                listener(event, phase, window, cx);
            })
        }

        for listener in key_up_listeners {
            window.on_key_event(move |event: &KeyUpEvent, phase, window, cx| {
                listener(event, phase, window, cx);
            })
        }

        for listener in modifiers_changed_listeners {
            window.on_modifiers_changed(move |event: &ModifiersChangedEvent, window, cx| {
                listener(event, window, cx);
            })
        }

        for (action_type, action_disc, listener) in action_listeners {
            window.on_action(action_type, action_disc, listener)
        }
    }

    fn paint_hover_group_handler(&self, window: &mut Window, cx: &mut App) {
        let group_hitbox = self
            .group_hover_style
            .as_ref()
            .and_then(|group_hover| GroupHitboxes::get(&group_hover.group, cx));

        if let Some(group_hitbox) = group_hitbox {
            let was_hovered = group_hitbox.is_hovered(window);
            let current_view = window.current_view();
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                let hovered = group_hitbox.is_hovered(window);
                if phase == DispatchPhase::Capture && hovered != was_hovered {
                    cx.notify(current_view);
                }
            });
        }
    }

    fn paint_scroll_listener(
        &self,
        hitbox: &Hitbox,
        style: &Style,
        window: &mut Window,
        _cx: &mut App,
    ) {
        if let Some(scroll_offset) = self.scroll_offset.clone() {
            let overflow = style.overflow;
            let allow_concurrent_scroll = style.allow_concurrent_scroll;
            let restrict_scroll_to_axis = style.restrict_scroll_to_axis;
            let line_height = window.line_height();
            let padding = style
                .padding
                .to_pixels(hitbox.bounds.size.into(), window.rem_size());
            let scroll_max = (self.content_size
                + size(padding.left + padding.right, padding.top + padding.bottom)
                - hitbox.bounds.size)
                .map(|pixels| (pixels * 100.).round() / 100.)
                .max(&Default::default());
            let hitbox = hitbox.clone();
            let current_view = window.current_view();
            window.on_scroll_event_for_state(&scroll_offset.clone(), move |event, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    let mut scroll_offset = scroll_offset.borrow_mut();
                    let old_scroll_offset = *scroll_offset;
                    let delta = event.delta.pixel_delta(line_height);

                    let mut delta_x = Pixels::ZERO;
                    if overflow.x == Overflow::Scroll {
                        if !delta.x.is_zero() {
                            delta_x = delta.x;
                        } else if !restrict_scroll_to_axis && overflow.y != Overflow::Scroll {
                            delta_x = delta.y;
                        }
                    }
                    let mut delta_y = Pixels::ZERO;
                    if overflow.y == Overflow::Scroll {
                        if !delta.y.is_zero() {
                            delta_y = delta.y;
                        } else if !restrict_scroll_to_axis && overflow.x != Overflow::Scroll {
                            delta_y = delta.x;
                        }
                    }
                    if !allow_concurrent_scroll && !delta_x.is_zero() && !delta_y.is_zero() {
                        if delta_x.abs() > delta_y.abs() {
                            delta_y = Pixels::ZERO;
                        } else {
                            delta_x = Pixels::ZERO;
                        }
                    }
                    scroll_offset.y = (scroll_offset.y + delta_y).clamp(-scroll_max.height, px(0.));
                    scroll_offset.x = (scroll_offset.x + delta_x).clamp(-scroll_max.width, px(0.));
                    if *scroll_offset != old_scroll_offset {
                        cx.stop_propagation();
                        window.invalidate_scrolled_layer(&hitbox);
                        cx.notify(current_view);
                    }
                }
            });
        }
    }

    /// Compute the visual style for this element, based on the current bounds and the element's state.
    pub fn compute_style(
        &self,
        global_id: Option<&GlobalElementId>,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> Style {
        window.with_optional_element_state(global_id, |element_state, window| {
            let mut element_state =
                element_state.map(|element_state| element_state.unwrap_or_default());
            let style = self.compute_style_internal(hitbox, element_state.as_mut(), window, cx);
            (style, element_state)
        })
    }

    /// Called from internal methods that have already called with_element_state.
    fn compute_style_internal(
        &self,
        hitbox: Option<&Hitbox>,
        element_state: Option<&mut InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Style {
        let mut style = Style::default();
        style.refine(&self.base_style);

        if let Some(focus_handle) = self.tracked_focus_handle.as_ref() {
            if let Some(in_focus_style) = self.in_focus_style.as_ref()
                && focus_handle.within_focused(window, cx)
            {
                style.refine(in_focus_style);
            }

            if let Some(focus_style) = self.focus_style.as_ref()
                && focus_handle.is_focused(window)
            {
                style.refine(focus_style);
            }

            if let Some(focus_visible_style) = self.focus_visible_style.as_ref()
                && focus_handle.is_focused(window)
                && window.last_input_was_keyboard()
            {
                style.refine(focus_visible_style);
            }
        }

        if let Some(hitbox) = hitbox {
            if !cx.has_active_drag() {
                if let Some(group_hover) = self.group_hover_style.as_ref()
                    && let Some(group_hitbox_id) = GroupHitboxes::get(&group_hover.group, cx)
                    && group_hitbox_id.is_hovered(window)
                {
                    style.refine(&group_hover.style);
                }

                if let Some(hover_style) = self.hover_style.as_ref()
                    && hitbox.is_hovered(window)
                {
                    style.refine(hover_style);
                }
            }

            if let Some(drag) = cx.active_drag.take() {
                let mut can_drop = true;
                if let Some(can_drop_predicate) = &self.can_drop_predicate {
                    can_drop = can_drop_predicate(drag.value.as_ref(), window, cx);
                }

                if can_drop {
                    for (state_type, group_drag_style) in &self.group_drag_over_styles {
                        if let Some(group_hitbox_id) =
                            GroupHitboxes::get(&group_drag_style.group, cx)
                            && *state_type == drag.value.as_ref().type_id()
                            && group_hitbox_id.is_hovered(window)
                        {
                            style.refine(&group_drag_style.style);
                        }
                    }

                    for (state_type, build_drag_over_style) in &self.drag_over_styles {
                        if *state_type == drag.value.as_ref().type_id() && hitbox.is_hovered(window)
                        {
                            style.refine(&build_drag_over_style(drag.value.as_ref(), window, cx));
                        }
                    }
                }

                style.mouse_cursor = drag.cursor_style;
                cx.active_drag = Some(drag);
            }
        }

        if let Some(element_state) = element_state {
            let clicked_state = element_state
                .clicked_state
                .get_or_insert_with(Default::default)
                .borrow();
            if clicked_state.group
                && let Some(group) = self.group_active_style.as_ref()
            {
                style.refine(&group.style)
            }

            if let Some(active_style) = self.active_style.as_ref()
                && clicked_state.element
            {
                style.refine(active_style)
            }
        }

        style
    }
}

/// The per-frame state of an interactive element. Used for tracking stateful interactions like clicks
/// and scroll offsets.
#[derive(Default)]
pub struct InteractiveElementState {
    pub(crate) focus_handle: Option<FocusHandle>,
    pub(crate) clicked_state: Option<Rc<RefCell<ElementClickedState>>>,
    pub(crate) hover_state: Option<Rc<RefCell<bool>>>,
    pub(crate) pending_mouse_down: Option<Rc<RefCell<Option<MouseDownEvent>>>>,
    pub(crate) scroll_offset: Option<Rc<RefCell<Point<Pixels>>>>,
    pub(crate) active_tooltip: Option<Rc<RefCell<Option<ActiveTooltip>>>>,
    pub(crate) transition: Option<StyleTransition>,
}

/// Whether or not the element or a group that contains it is clicked by the mouse.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
pub struct ElementClickedState {
    /// True if this element's group has been clicked, false otherwise
    pub group: bool,

    /// True if this element has been clicked, false otherwise
    pub element: bool,
}

impl ElementClickedState {
    fn is_clicked(&self) -> bool {
        self.group || self.element
    }
}

pub(crate) enum ActiveTooltip {
    /// Currently delaying before showing the tooltip.
    WaitingForShow { _task: Task<()> },
    /// Tooltip is visible, element was hovered or for hoverable tooltips, the tooltip was hovered.
    Visible {
        tooltip: AnyTooltip,
        is_hoverable: bool,
    },
    /// Tooltip is visible and hoverable, but the mouse is no longer hovering. Currently delaying
    /// before hiding it.
    WaitingForHide {
        tooltip: AnyTooltip,
        _task: Task<()>,
    },
}

pub(crate) fn clear_active_tooltip(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    owner_view: EntityId,
    cx: &mut App,
) {
    match active_tooltip.borrow_mut().take() {
        None | Some(ActiveTooltip::WaitingForShow { .. }) => {}
        Some(ActiveTooltip::Visible { .. } | ActiveTooltip::WaitingForHide { .. }) => {
            cx.notify(owner_view)
        }
    }
}

pub(crate) fn clear_active_tooltip_if_not_hoverable(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    owner_view: EntityId,
    cx: &mut App,
) {
    let should_clear = match active_tooltip.borrow().as_ref() {
        None => false,
        Some(ActiveTooltip::WaitingForShow { .. }) => false,
        Some(ActiveTooltip::Visible { is_hoverable, .. }) => !is_hoverable,
        Some(ActiveTooltip::WaitingForHide { .. }) => false,
    };
    if should_clear {
        active_tooltip.borrow_mut().take();
        cx.notify(owner_view);
    }
}

pub(crate) fn set_tooltip_on_window(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    window: &mut Window,
) -> Option<TooltipId> {
    let tooltip = match active_tooltip.borrow().as_ref() {
        None => return None,
        Some(ActiveTooltip::WaitingForShow { .. }) => return None,
        Some(ActiveTooltip::Visible { tooltip, .. }) => tooltip.clone(),
        Some(ActiveTooltip::WaitingForHide { tooltip, .. }) => tooltip.clone(),
    };
    Some(window.set_tooltip(tooltip))
}

pub(crate) fn register_tooltip_mouse_handlers(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_id: Option<TooltipId>,
    build_tooltip: Rc<dyn Fn(&mut Window, &mut App) -> Option<(AnyView, bool)>>,
    check_is_hovered: Rc<dyn Fn(&Window) -> bool>,
    check_is_hovered_during_prepaint: Rc<dyn Fn(&Window) -> bool>,
    window: &mut Window,
) {
    // The view that has the element asks for the tooltip while it is
    // prepainted, so it is the one to repaint when that changes.
    let owner_view = window.current_view();
    window.on_mouse_event({
        let active_tooltip = active_tooltip.clone();
        let build_tooltip = build_tooltip.clone();
        let check_is_hovered = check_is_hovered.clone();
        move |_: &MouseMoveEvent, phase, window, cx| {
            handle_tooltip_mouse_move(
                &active_tooltip,
                tooltip_id,
                owner_view,
                &build_tooltip,
                &check_is_hovered,
                &check_is_hovered_during_prepaint,
                phase,
                window,
                cx,
            )
        }
    });

    window.on_mouse_event({
        let active_tooltip = active_tooltip.clone();
        move |_: &MouseDownEvent, _phase, window: &mut Window, cx| {
            if !tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window)) {
                clear_active_tooltip_if_not_hoverable(&active_tooltip, owner_view, cx);
            }
        }
    });

    window.on_mouse_event({
        let active_tooltip = active_tooltip.clone();
        move |_: &ScrollWheelEvent, _phase, window: &mut Window, cx| {
            if !tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window)) {
                clear_active_tooltip_if_not_hoverable(&active_tooltip, owner_view, cx);
            }
        }
    });
}

/// Handles displaying tooltips when an element is hovered.
///
/// The mouse hovering logic also relies on being called from window prepaint in order to handle the
/// case where the element the tooltip is on is not rendered - in that case its mouse listeners are
/// also not registered. During window prepaint, `Hitbox::is_hovered` still answers for the last
/// frame, so `check_is_hovered_during_prepaint` asks about the one being built.
///
fn handle_tooltip_mouse_move(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_id: Option<TooltipId>,
    owner_view: EntityId,
    build_tooltip: &Rc<dyn Fn(&mut Window, &mut App) -> Option<(AnyView, bool)>>,
    check_is_hovered: &Rc<dyn Fn(&Window) -> bool>,
    check_is_hovered_during_prepaint: &Rc<dyn Fn(&Window) -> bool>,
    phase: DispatchPhase,
    window: &mut Window,
    cx: &mut App,
) {
    // Separates logic for what mutation should occur from applying it, to avoid overlapping
    // RefCell borrows.
    enum Action {
        None,
        CancelShow,
        ScheduleShow,
        UpdateVisible,
    }

    let action = match active_tooltip.borrow().as_ref() {
        None => {
            let is_hovered = check_is_hovered(window);
            if is_hovered && phase.bubble() {
                Action::ScheduleShow
            } else {
                Action::None
            }
        }
        Some(ActiveTooltip::WaitingForShow { .. }) => {
            let is_hovered = check_is_hovered(window);
            if is_hovered {
                Action::None
            } else {
                Action::CancelShow
            }
        }
        // What to do about these is decided in `check_visible_and_update`, in
        // the frame asked for here.
        Some(tooltip @ (ActiveTooltip::Visible { .. } | ActiveTooltip::WaitingForHide { .. })) => {
            let stays = matches!(tooltip, ActiveTooltip::Visible { .. });
            let is_hovered = check_is_hovered(window)
                || tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window));
            if is_hovered != stays && phase.bubble() {
                Action::UpdateVisible
            } else {
                Action::None
            }
        }
    };

    match action {
        Action::None => {}
        Action::CancelShow => {
            // Cancel waiting to show tooltip when it is no longer hovered.
            active_tooltip.borrow_mut().take();
        }
        Action::UpdateVisible => cx.notify(owner_view),
        Action::ScheduleShow => {
            let delayed_show_task = window.spawn(cx, {
                let active_tooltip = active_tooltip.clone();
                let build_tooltip = build_tooltip.clone();
                let check_is_hovered_during_prepaint = check_is_hovered_during_prepaint.clone();
                async move |cx| {
                    cx.background_executor().timer(TOOLTIP_SHOW_DELAY).await;
                    cx.update(|window, cx| {
                        let new_tooltip =
                            build_tooltip(window, cx).map(|(view, tooltip_is_hoverable)| {
                                // Weak: `active_tooltip` holds this closure.
                                let active_tooltip = Rc::downgrade(&active_tooltip);
                                ActiveTooltip::Visible {
                                    tooltip: AnyTooltip {
                                        view,
                                        mouse_position: window.mouse_position(),
                                        check_visible_and_update: Rc::new(
                                            move |tooltip_bounds, window, cx| {
                                                let Some(active_tooltip) = active_tooltip.upgrade()
                                                else {
                                                    return false;
                                                };
                                                handle_tooltip_check_visible_and_update(
                                                    &active_tooltip,
                                                    tooltip_is_hoverable,
                                                    &check_is_hovered_during_prepaint,
                                                    tooltip_bounds,
                                                    owner_view,
                                                    window,
                                                    cx,
                                                )
                                            },
                                        ),
                                    },
                                    is_hoverable: tooltip_is_hoverable,
                                }
                            });
                        *active_tooltip.borrow_mut() = new_tooltip;
                        cx.notify(owner_view);
                    })
                    .ok();
                }
            });
            active_tooltip
                .borrow_mut()
                .replace(ActiveTooltip::WaitingForShow {
                    _task: delayed_show_task,
                });
        }
    }
}

/// Returns a callback which will be called by window prepaint to update tooltip visibility. The
/// purpose of doing this logic here instead of the mouse move handler is that the mouse move
/// handler won't get called when the element is not painted (e.g. via use of `visible_on_hover`).
fn handle_tooltip_check_visible_and_update(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_is_hoverable: bool,
    check_is_hovered: &Rc<dyn Fn(&Window) -> bool>,
    tooltip_bounds: Bounds<Pixels>,
    owner_view: EntityId,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    // Separates logic for what mutation should occur from applying it, to avoid overlapping RefCell
    // borrows.
    enum Action {
        None,
        Hide,
        ScheduleHide(AnyTooltip),
        CancelHide(AnyTooltip),
    }

    let is_hovered = check_is_hovered(window)
        || (tooltip_is_hoverable && tooltip_bounds.contains(&window.mouse_position()));
    let action = match active_tooltip.borrow().as_ref() {
        Some(ActiveTooltip::Visible { tooltip, .. }) => {
            if is_hovered {
                Action::None
            } else {
                if tooltip_is_hoverable {
                    Action::ScheduleHide(tooltip.clone())
                } else {
                    Action::Hide
                }
            }
        }
        Some(ActiveTooltip::WaitingForHide { tooltip, .. }) => {
            if is_hovered {
                Action::CancelHide(tooltip.clone())
            } else {
                Action::None
            }
        }
        None | Some(ActiveTooltip::WaitingForShow { .. }) => Action::None,
    };

    match action {
        Action::None => {}
        Action::Hide => clear_active_tooltip(active_tooltip, owner_view, cx),
        Action::ScheduleHide(tooltip) => {
            let delayed_hide_task = window.spawn(cx, {
                let active_tooltip = active_tooltip.clone();
                async move |cx| {
                    cx.background_executor()
                        .timer(HOVERABLE_TOOLTIP_HIDE_DELAY)
                        .await;
                    if active_tooltip.borrow_mut().take().is_some() {
                        cx.update(|_, cx| cx.notify(owner_view)).ok();
                    }
                }
            });
            active_tooltip
                .borrow_mut()
                .replace(ActiveTooltip::WaitingForHide {
                    tooltip,
                    _task: delayed_hide_task,
                });
        }
        Action::CancelHide(tooltip) => {
            // Cancel waiting to hide tooltip when it becomes hovered.
            active_tooltip.borrow_mut().replace(ActiveTooltip::Visible {
                tooltip,
                is_hoverable: true,
            });
        }
    }

    active_tooltip.borrow().is_some()
}

#[derive(Default)]
pub(crate) struct GroupHitboxes(HashMap<SharedString, SmallVec<[HitboxId; 1]>>);

impl Global for GroupHitboxes {}

impl GroupHitboxes {
    pub fn get(name: &SharedString, cx: &mut App) -> Option<HitboxId> {
        cx.default_global::<Self>()
            .0
            .get(name)
            .and_then(|bounds_stack| bounds_stack.last())
            .cloned()
    }

    pub fn push(name: SharedString, hitbox_id: HitboxId, cx: &mut App) {
        cx.default_global::<Self>()
            .0
            .entry(name)
            .or_default()
            .push(hitbox_id);
    }

    pub fn pop(name: &SharedString, cx: &mut App) {
        cx.default_global::<Self>().0.get_mut(name).unwrap().pop();
    }
}

/// A wrapper around an element that can store state, produced after assigning an ElementId.
pub struct Stateful<E> {
    pub(crate) element: E,
}

impl Stateful<Div> {
    /// Preserve the label on the wrapped div.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.element = self.element.aria_label(label);
        self
    }
}

impl<E> Styled for Stateful<E>
where
    E: Styled,
{
    fn style(&mut self) -> &mut StyleRefinement {
        self.element.style()
    }
}

impl<E> StatefulInteractiveElement for Stateful<E>
where
    E: Element,
    Self: InteractiveElement,
{
}

impl<E> InteractiveElement for Stateful<E>
where
    E: InteractiveElement,
{
    fn interactivity(&mut self) -> &mut Interactivity {
        self.element.interactivity()
    }
}

impl<E> Element for Stateful<E>
where
    E: Element,
{
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn a11y_role(&self) -> Option<crate::Role> {
        self.element.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut crate::accesskit::Node) {
        self.element.write_a11y_info(node);
    }

    fn id(&self) -> Option<ElementId> {
        self.element.id()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        self.element.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.element.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> E::PrepaintState {
        self.element
            .prepaint(id, inspector_id, bounds, state, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.paint(
            id,
            inspector_id,
            bounds,
            request_layout,
            prepaint,
            window,
            cx,
        );
    }

    /// Forwarded like every other phase.
    ///
    /// `Stateful` calls the inner element's trait methods directly rather than
    /// going through a `Drawable`, so the inner element is never handed to the
    /// walk that calls `on_frame`. Without this, `.id(..)` — which is on
    /// essentially every element worth naming, including every one that could
    /// hold a layer — silently discarded the element's effect.
    fn on_frame(&mut self, geom: ElementGeometry, window: &mut Window, cx: &mut App) {
        self.element.on_frame(geom, window, cx);
    }
}

impl<E> IntoElement for Stateful<E>
where
    E: Element,
{
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl<E> ParentElement for Stateful<E>
where
    E: ParentElement,
{
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.element.extend(elements)
    }
}

/// Represents an element that can be scrolled *to* in its parent element.
/// Contrary to [ScrollHandle::scroll_to_active_item], an anchored element does not have to be an immediate child of the parent.
#[derive(Clone)]
pub struct ScrollAnchor {
    handle: ScrollHandle,
    last_origin: Rc<RefCell<Point<Pixels>>>,
}

impl ScrollAnchor {
    /// Creates a [ScrollAnchor] associated with a given [ScrollHandle].
    pub fn for_handle(handle: ScrollHandle) -> Self {
        Self {
            handle,
            last_origin: Default::default(),
        }
    }
    /// Request scroll to this item on the next frame.
    pub fn scroll_to(&self, window: &mut Window, _cx: &mut App) {
        let this = self.clone();

        window.on_next_frame(move |_, _| {
            let viewport_bounds = this.handle.bounds();
            let self_bounds = *this.last_origin.borrow();
            this.handle.set_offset(viewport_bounds.origin - self_bounds);
        });
    }
}

#[derive(Default, Debug)]
struct ScrollHandleState {
    offset: Rc<RefCell<Point<Pixels>>>,
    bounds: Bounds<Pixels>,
    max_offset: Size<Pixels>,
    child_bounds: Vec<Bounds<Pixels>>,
    scroll_to_bottom: bool,
    overflow: Point<Overflow>,
    active_item: Option<ScrollActiveItem>,
}

#[derive(Default, Debug, Clone, Copy)]
struct ScrollActiveItem {
    index: usize,
    strategy: ScrollStrategy,
}

#[derive(Default, Debug, Clone, Copy)]
enum ScrollStrategy {
    #[default]
    FirstVisible,
    Top,
}

/// A handle to the scrollable aspects of an element.
/// Used for accessing scroll state, like the current scroll offset,
/// and for mutating the scroll state, like scrolling to a specific child.
#[derive(Clone, Debug)]
pub struct ScrollHandle(Rc<RefCell<ScrollHandleState>>);

impl Default for ScrollHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollHandle {
    /// Construct a new scroll handle.
    pub fn new() -> Self {
        Self(Rc::default())
    }

    /// Get the current scroll offset.
    pub fn offset(&self) -> Point<Pixels> {
        *self.0.borrow().offset.borrow()
    }

    /// Get the maximum scroll offset.
    pub fn max_offset(&self) -> Size<Pixels> {
        self.0.borrow().max_offset
    }

    /// Get the top child that's scrolled into view.
    pub fn top_item(&self) -> usize {
        let state = self.0.borrow();
        let top = state.bounds.top() - state.offset.borrow().y;

        match state.child_bounds.binary_search_by(|bounds| {
            if top < bounds.top() {
                Ordering::Greater
            } else if top > bounds.bottom() {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }) {
            Ok(ix) => ix,
            Err(ix) => ix.min(state.child_bounds.len().saturating_sub(1)),
        }
    }

    /// Get the bottom child that's scrolled into view.
    pub fn bottom_item(&self) -> usize {
        let state = self.0.borrow();
        let bottom = state.bounds.bottom() - state.offset.borrow().y;

        match state.child_bounds.binary_search_by(|bounds| {
            if bottom < bounds.top() {
                Ordering::Greater
            } else if bottom > bounds.bottom() {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }) {
            Ok(ix) => ix,
            Err(ix) => ix.min(state.child_bounds.len().saturating_sub(1)),
        }
    }

    /// Return the bounds into which this child is painted
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().bounds
    }

    /// Get the bounds for a specific child.
    pub fn bounds_for_item(&self, ix: usize) -> Option<Bounds<Pixels>> {
        self.0.borrow().child_bounds.get(ix).cloned()
    }

    /// Update [ScrollHandleState]'s active item for scrolling to in prepaint
    pub fn scroll_to_item(&self, ix: usize) {
        let mut state = self.0.borrow_mut();
        state.active_item = Some(ScrollActiveItem {
            index: ix,
            strategy: ScrollStrategy::default(),
        });
    }

    /// Update [ScrollHandleState]'s active item for scrolling to in prepaint
    /// This scrolls the minimal amount to ensure that the child is the first visible element
    pub fn scroll_to_top_of_item(&self, ix: usize) {
        let mut state = self.0.borrow_mut();
        state.active_item = Some(ScrollActiveItem {
            index: ix,
            strategy: ScrollStrategy::Top,
        });
    }

    /// Scrolls the minimal amount to either ensure that the child is
    /// fully visible or the top element of the view depends on the
    /// scroll strategy
    fn scroll_to_active_item(&self) {
        let mut state = self.0.borrow_mut();

        let Some(active_item) = state.active_item else {
            return;
        };

        let active_item = match state.child_bounds.get(active_item.index) {
            Some(bounds) => {
                let mut scroll_offset = state.offset.borrow_mut();

                match active_item.strategy {
                    ScrollStrategy::FirstVisible => {
                        if state.overflow.y == Overflow::Scroll {
                            if bounds.top() + scroll_offset.y < state.bounds.top() {
                                scroll_offset.y = state.bounds.top() - bounds.top();
                            } else if bounds.bottom() + scroll_offset.y > state.bounds.bottom() {
                                scroll_offset.y = state.bounds.bottom() - bounds.bottom();
                            }
                        }
                    }
                    ScrollStrategy::Top => {
                        scroll_offset.y = state.bounds.top() - bounds.top();
                    }
                }

                if state.overflow.x == Overflow::Scroll {
                    if bounds.left() + scroll_offset.x < state.bounds.left() {
                        scroll_offset.x = state.bounds.left() - bounds.left();
                    } else if bounds.right() + scroll_offset.x > state.bounds.right() {
                        scroll_offset.x = state.bounds.right() - bounds.right();
                    }
                }
                None
            }
            None => Some(active_item),
        };
        state.active_item = active_item;
    }

    /// Scrolls to the bottom.
    pub fn scroll_to_bottom(&self) {
        let mut state = self.0.borrow_mut();
        state.scroll_to_bottom = true;
    }

    /// Set the offset explicitly. The offset is the distance from the top left of the
    /// parent container to the top left of the first child.
    /// As you scroll further down the offset becomes more negative.
    pub fn set_offset(&self, mut position: Point<Pixels>) {
        let state = self.0.borrow();
        *state.offset.borrow_mut() = position;
    }

    /// Get the logical scroll top, based on a child index and a pixel offset.
    pub fn logical_scroll_top(&self) -> (usize, Pixels) {
        let ix = self.top_item();
        let state = self.0.borrow();

        if let Some(child_bounds) = state.child_bounds.get(ix) {
            (
                ix,
                child_bounds.top() + state.offset.borrow().y - state.bounds.top(),
            )
        } else {
            (ix, px(0.))
        }
    }

    /// Get the logical scroll bottom, based on a child index and a pixel offset.
    pub fn logical_scroll_bottom(&self) -> (usize, Pixels) {
        let ix = self.bottom_item();
        let state = self.0.borrow();

        if let Some(child_bounds) = state.child_bounds.get(ix) {
            (
                ix,
                child_bounds.bottom() + state.offset.borrow().y - state.bounds.bottom(),
            )
        } else {
            (ix, px(0.))
        }
    }

    /// Get the count of children for scrollable item.
    pub fn children_count(&self) -> usize {
        self.0.borrow().child_bounds.len()
    }
}

#[cfg(test)]
mod tooltip_tests {
    use super::*;
    use crate::{
        AppContext as _, Context, Modifiers, Render, TestAppContext, VisualTestContext, div,
        util::FluentBuilder as _,
    };
    use std::cell::Cell;

    struct Tooltip;

    impl Render for Tooltip {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size(px(20.))
        }
    }

    /// A panel with one element that has a tooltip, at (50, 50).
    #[derive(Default)]
    struct Panel {
        layer: bool,
        background: bool,
        covered: bool,
    }

    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let panel = div()
                .id("panel")
                .absolute()
                .left(px(50.))
                .top(px(50.))
                .size(px(200.))
                .when(self.background, |panel| panel.bg(crate::white()))
                .when(self.layer, |panel| panel.layer())
                .child(
                    div()
                        .id("target")
                        .size(px(40.))
                        .tooltip(|_, cx| cx.new(|_| Tooltip).into()),
                );
            div().size_full().child(panel).when(self.covered, |root| {
                root.child(div().absolute().size_full().occlude())
            })
        }
    }

    fn hover_target(cx: &mut VisualTestContext) -> bool {
        cx.simulate_mouse_move(point(px(60.), px(60.)), None, Modifiers::default());
        cx.executor().advance_clock(TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        tooltip_shown(cx)
    }

    fn tooltip_shown(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, _| window.tooltip_bounds.is_some())
    }

    #[gpui::test]
    fn a_tooltip_shows_whatever_is_painted_under_its_element(cx: &mut TestAppContext) {
        for (layer, background) in [(false, false), (false, true), (true, false), (true, true)] {
            let (_, cx) = cx.add_window_view(|_, _| Panel {
                layer,
                background,
                covered: false,
            });
            assert!(
                hover_target(cx),
                "no tooltip with layer: {layer}, background: {background}"
            );
        }
    }

    #[gpui::test]
    fn a_tooltip_goes_away_when_something_covers_its_element(cx: &mut TestAppContext) {
        let (panel, cx) = cx.add_window_view(|_, _| Panel::default());
        assert!(hover_target(cx));

        panel.update(cx, |panel, cx| {
            panel.covered = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!tooltip_shown(cx));
    }

    #[gpui::test]
    fn a_tooltip_goes_away_when_the_mouse_leaves_its_element(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Panel::default());
        assert!(hover_target(cx));

        cx.simulate_mouse_move(point(px(300.), px(300.)), None, Modifiers::default());
        cx.run_until_parked();
        assert!(!tooltip_shown(cx));
    }

    #[gpui::test]
    fn a_tooltip_repaints_only_the_view_that_has_it(cx: &mut TestAppContext) {
        struct Sibling(Rc<Cell<usize>>);

        impl Render for Sibling {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
            }
        }

        struct Root {
            panel: Entity<Panel>,
            sibling: Entity<Sibling>,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let whole = StyleRefinement::default().absolute().size_full();
                div()
                    .size_full()
                    .child(AnyView::from(self.sibling.clone()).cached(whole.clone()))
                    .child(AnyView::from(self.panel.clone()).cached(whole))
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view({
            let renders = renders.clone();
            move |_, cx| Root {
                panel: cx.new(|_| Panel::default()),
                sibling: cx.new(|_| Sibling(renders)),
            }
        });
        let before = renders.get();
        assert!(hover_target(cx));
        cx.simulate_mouse_move(point(px(300.), px(300.)), None, Modifiers::default());
        cx.run_until_parked();
        assert!(!tooltip_shown(cx));
        assert_eq!(renders.get(), before);
    }
}
