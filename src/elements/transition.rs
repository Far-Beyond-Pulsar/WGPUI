//! Moves an element from the look of one state to that of the next, for
//! [`StatefulInteractiveElement::transition`](crate::StatefulInteractiveElement::transition).

use crate::{
    Animation, Background, BackgroundTag, BoxShadow, Fill, Hsla, Rgba, Style, time_ext::Instant,
};

/// The parts of a style that can change gradually without a new layout.
#[derive(Clone, Debug, PartialEq)]
struct Look {
    background: Option<Fill>,
    border_color: Option<Hsla>,
    box_shadow: Vec<BoxShadow>,
    opacity: f32,
}

impl Look {
    fn of(style: &Style) -> Self {
        Self {
            background: style.background.clone(),
            border_color: style.border_color,
            box_shadow: style.box_shadow.clone(),
            opacity: style.opacity.unwrap_or(1.),
        }
    }

    fn mix(&self, to: &Self, amount: f32) -> Self {
        Self {
            background: mix_fill(self.background.as_ref(), to.background.as_ref(), amount),
            border_color: mix_color(self.border_color, to.border_color, amount),
            box_shadow: mix_shadows(&self.box_shadow, &to.box_shadow, amount),
            opacity: mix_number(self.opacity, to.opacity, amount),
        }
    }

    fn apply_to(self, style: &mut Style) {
        style.background = self.background;
        style.border_color = self.border_color;
        style.box_shadow = self.box_shadow;
        style.opacity = (self.opacity != 1.).then_some(self.opacity);
    }
}

/// Where an element is between the look it had and the one it is to have.
pub(crate) struct StyleTransition {
    from: Look,
    to: Look,
    /// `None` once `to` is reached.
    started: Option<Instant>,
}

impl StyleTransition {
    /// Give `style`, the one the element is to have, the look it has at `now`.
    /// Returns whether it is still changing.
    ///
    /// An element that was not drawn before starts with the look it is to
    /// have. One whose target changes midway goes on from the look it has. One
    /// that is not `visible` has nothing to show, so it is done at once.
    pub(crate) fn advance(
        transition: &mut Option<Self>,
        style: &mut Style,
        animation: &Animation,
        now: Instant,
        visible: bool,
    ) -> bool {
        let target = Look::of(style);
        let Some(transition) = transition else {
            *transition = Some(Self {
                from: target.clone(),
                to: target,
                started: None,
            });
            return false;
        };

        if target != transition.to {
            transition.from = transition.look_at(animation, now);
            transition.to = target;
            transition.started = Some(now);
        }
        let done = transition
            .started
            .is_none_or(|started| now - started >= animation.duration);
        if done || !visible {
            transition.started = None;
            return false;
        }

        transition.look_at(animation, now).apply_to(style);
        true
    }

    fn look_at(&self, animation: &Animation, now: Instant) -> Look {
        match self.started {
            Some(started) if now - started < animation.duration => {
                let elapsed = (now - started).as_secs_f32() / animation.duration.as_secs_f32();
                self.from.mix(&self.to, (animation.easing)(elapsed))
            }
            _ => self.to.clone(),
        }
    }
}

fn mix_number(from: f32, to: f32, amount: f32) -> f32 {
    from + (to - from) * amount
}

/// A color that is not there fades in or out as the other one, transparent.
fn mix_color(from: Option<Hsla>, to: Option<Hsla>, amount: f32) -> Option<Hsla> {
    let transparent = |color: Hsla| Hsla { a: 0., ..color };
    let (from, to) = match (from, to) {
        (None, None) => return None,
        (Some(from), None) => (from, transparent(from)),
        (None, Some(to)) => (transparent(to), to),
        (Some(from), Some(to)) => (from, to),
    };
    if from == to {
        return Some(to);
    }

    let (from, to) = (Rgba::from(from), Rgba::from(to));
    let alpha = mix_number(from.a, to.a, amount).clamp(0., 1.);
    if alpha == 0. {
        return Some(transparent(to.into()));
    }
    // Weighted by alpha, so that fading to transparent does not pass through
    // the color that happens to be under it, usually black.
    let channel = |from_channel: f32, to_channel: f32| {
        (mix_number(from_channel * from.a, to_channel * to.a, amount) / alpha).clamp(0., 1.)
    };
    Some(
        Rgba {
            r: channel(from.r, to.r),
            g: channel(from.g, to.g),
            b: channel(from.b, to.b),
            a: alpha,
        }
        .into(),
    )
}

/// Gradients and patterns change at once: there is nothing between two of them
/// that the renderer could draw.
fn mix_fill(from: Option<&Fill>, to: Option<&Fill>, amount: f32) -> Option<Fill> {
    let solid = |fill: Option<&Fill>| match fill {
        None => Some(None),
        Some(Fill::Color(Background {
            tag: BackgroundTag::Solid,
            solid,
            ..
        })) => Some(Some(*solid)),
        Some(_) => None,
    };
    match (solid(from), solid(to)) {
        (Some(from), Some(to)) => mix_color(from, to, amount).map(|color| color.into()),
        _ => to.cloned(),
    }
}

/// A shadow only one side has fades in or out where it is.
fn mix_shadows(from: &[BoxShadow], to: &[BoxShadow], amount: f32) -> Vec<BoxShadow> {
    let faded = |shadow: &BoxShadow, alpha: f32| BoxShadow {
        color: Hsla {
            a: shadow.color.a * alpha.clamp(0., 1.),
            ..shadow.color
        },
        ..shadow.clone()
    };
    (0..from.len().max(to.len()))
        .filter_map(|index| match (from.get(index), to.get(index)) {
            (Some(from), Some(to)) => Some(BoxShadow {
                color: mix_color(Some(from.color), Some(to.color), amount)?,
                offset: from.offset + (to.offset - from.offset) * amount,
                blur_radius: (from.blur_radius + (to.blur_radius - from.blur_radius) * amount)
                    .max(crate::Pixels::ZERO),
                spread_radius: from.spread_radius
                    + (to.spread_radius - from.spread_radius) * amount,
            }),
            (Some(from), None) => Some(faded(from, 1. - amount)),
            (None, Some(to)) => Some(faded(to, amount)),
            (None, None) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, Modifiers,
        ParentElement as _, Pixels, Render, StatefulInteractiveElement as _, Styled as _,
        TestAppContext, VisualTestContext, Window, div, point, px, rgb, rgba,
    };
    use std::time::Duration;

    fn style(color: Option<Hsla>) -> Style {
        Style {
            background: color.map(Into::into),
            ..Default::default()
        }
    }

    fn color(style: &Style) -> Option<u32> {
        let color = style.background.as_ref()?.color()?.solid;
        Some(Rgba::from(color).into())
    }

    /// Advances one transition over 100 ms, returning the color it shows and
    /// whether it is still changing.
    fn run(steps: &[(u64, Option<Hsla>)]) -> Vec<(Option<u32>, bool)> {
        let start = Instant::now();
        let animation = Animation::new(Duration::from_millis(100));
        let mut transition = None;
        steps
            .iter()
            .map(|(milliseconds, target)| {
                let mut style = style(*target);
                let now = start + Duration::from_millis(*milliseconds);
                let running =
                    StyleTransition::advance(&mut transition, &mut style, &animation, now, true);
                (color(&style), running)
            })
            .collect()
    }

    #[test]
    fn a_color_changes_over_the_duration_and_then_rests() {
        let black = Some(rgb(0x000000).into());
        let white = Some(rgb(0xffffff).into());
        assert_eq!(
            run(&[
                (0, black),
                (500, white),
                (550, white),
                (600, white),
                (900, white)
            ]),
            [
                (Some(0x000000ff), false),
                (Some(0x000000ff), true),
                (Some(0x7f7f7fff), true),
                (Some(0xffffffff), false),
                (Some(0xffffffff), false),
            ]
        );
    }

    #[test]
    fn a_change_of_mind_goes_on_from_the_color_shown() {
        let black = Some(rgb(0x000000).into());
        let white = Some(rgb(0xffffff).into());
        assert_eq!(
            run(&[
                (0, black),
                (0, white),
                (50, black),
                (100, black),
                (150, black)
            ]),
            [
                (Some(0x000000ff), false),
                (Some(0x000000ff), true),
                (Some(0x7f7f7fff), true),
                (Some(0x3f3f3fff), true),
                (Some(0x000000ff), false),
            ]
        );
    }

    #[test]
    fn a_missing_color_fades_without_darkening() {
        let red = Some(rgb(0xff0000).into());
        let transparent_black = Some(rgba(0x00000000).into());
        for missing in [None, transparent_black] {
            let shown = run(&[(0, missing), (0, red), (50, red)]);
            assert_eq!(shown[2], (Some(0xff00007f), true));
        }
    }

    #[test]
    fn a_gradient_replaces_a_color_at_once() {
        let gradient: Fill = crate::linear_gradient(
            90.,
            crate::linear_color_stop(rgb(0xff0000), 0.),
            crate::linear_color_stop(rgb(0x00ff00), 1.),
        )
        .into();
        let red: Fill = rgb(0xff0000).into();
        assert_eq!(
            mix_fill(Some(&red), Some(&gradient), 0.1),
            Some(gradient.clone())
        );
        assert_eq!(mix_fill(Some(&gradient), Some(&red), 0.1), Some(red));
    }

    #[test]
    fn shadows_move_and_the_ones_only_one_side_has_fade() {
        let shadow = |offset: f32, alpha: f32| BoxShadow {
            color: Hsla {
                a: alpha,
                ..crate::black()
            },
            offset: point(px(0.), px(offset)),
            blur_radius: px(offset),
            spread_radius: px(0.),
        };
        let mixed = mix_shadows(&[shadow(2., 1.)], &[shadow(6., 1.), shadow(10., 0.5)], 0.5);
        assert_eq!(mixed, [shadow(4., 1.), shadow(10., 0.25)]);
        let mixed = mix_shadows(&[shadow(2., 1.)], &[], 0.25);
        assert_eq!(mixed, [shadow(2., 0.75)]);
    }

    /// One element away from the pointer, white, black under it, that takes
    /// `duration` to change.
    struct Panel {
        duration: Duration,
        top: Pixels,
    }

    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().overflow_hidden().child(
                div()
                    .id("target")
                    .absolute()
                    .left(px(100.))
                    .top(self.top)
                    .size(px(40.))
                    .bg(crate::white())
                    .hover(|style| style.bg(crate::black()))
                    .transition(Animation::new(self.duration)),
            )
        }
    }

    fn panel(
        duration: Duration,
        cx: &mut TestAppContext,
    ) -> (Entity<Panel>, &mut VisualTestContext) {
        cx.add_window_view(|_, _| Panel {
            duration,
            top: px(0.),
        })
    }

    /// The lightness of the element in a frame drawn now, and whether another
    /// frame was asked for.
    fn draw(cx: &mut VisualTestContext) -> (Option<f32>, bool) {
        cx.update(|window, cx| {
            window.next_frame_callbacks.take();
            window.draw(cx).clear();
            let lightness = window
                .rendered_frame
                .scene
                .quads
                .first()
                .map(|quad| quad.background.solid.l);
            (lightness, !window.next_frame_callbacks.borrow().is_empty())
        })
    }

    #[gpui::test]
    fn hovering_changes_the_element_gradually(cx: &mut TestAppContext) {
        let (_, cx) = panel(Duration::from_secs(3600), cx);
        assert_eq!(draw(cx), (Some(1.), false), "at rest");

        cx.simulate_mouse_move(point(px(120.), px(20.)), None, Modifiers::default());
        let (lightness, wants_frame) = draw(cx);
        assert!(lightness.unwrap() > 0.99, "it has an hour to turn black");
        assert!(wants_frame);
    }

    #[gpui::test]
    fn a_finished_transition_asks_for_no_frame(cx: &mut TestAppContext) {
        let (_, cx) = panel(Duration::from_millis(1), cx);
        cx.simulate_mouse_move(point(px(120.), px(20.)), None, Modifiers::default());
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(draw(cx), (Some(0.), false));
    }

    #[gpui::test]
    fn an_element_out_of_sight_asks_for_no_frame(cx: &mut TestAppContext) {
        let (panel, cx) = panel(Duration::from_secs(3600), cx);
        cx.simulate_mouse_move(point(px(120.), px(20.)), None, Modifiers::default());
        assert!(draw(cx).1);

        panel.update(cx, |panel, _| panel.top = px(-500.));
        assert!(!draw(cx).1);
    }
}
