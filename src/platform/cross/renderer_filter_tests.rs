//! Pixel tests of `blur` and `backdrop_blur`, drawn by the real renderer.

use crate::headless::HeadlessWindow;
use crate::{
    Context, Div, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, px, size,
};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];

/// A white window, red up to x = 100, with `content` on top.
struct Scene(fn(Div) -> Div);

impl Render for Scene {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        (self.0)(
            div()
                .size_full()
                .bg(crate::white())
                .child(square(0., 0., 100.).h(px(200.)).bg(crate::rgb(0xff0000))),
        )
    }
}

fn square(left: f32, top: f32, side: f32) -> Div {
    div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .size(px(side))
}

/// The colour at each point (logical pixels), or `None` without a GPU.
fn colors<const N: usize>(
    cx: &mut TestAppContext,
    scene: fn(Div) -> Div,
    points: [(f32, f32); N],
) -> Option<[[u8; 3]; N]> {
    let window = cx.open_window(size(px(300.), px(200.)), move |_, _| Scene(scene));
    let scale = window.update(cx, |_, window, _| window.scale_factor()).unwrap();
    let headless = HeadlessWindow::attach(window, cx)?;
    let pixels = headless.presented();
    let (width, _) = headless.size();
    Some(points.map(|(x, y)| {
        let index = ((y * scale) as usize * width as usize + (x * scale) as usize) * 4;
        [pixels[index], pixels[index + 1], pixels[index + 2]]
    }))
}

/// Between red and white: how much of the white shows, in green.
fn is_mixed([red, green, blue]: [u8; 3]) -> bool {
    red > 250 && (40..215).contains(&green) && green.abs_diff(blue) < 3
}

#[gpui::test]
fn a_backdrop_blur_mixes_what_is_behind_it_and_stays_under_later_content(cx: &mut TestAppContext) {
    let scene = |root: Div| {
        root.child(square(50., 50., 100.).backdrop_blur(px(8.)))
            .child(square(90., 120., 20.).bg(crate::rgb(0x0000ff)))
    };
    // The red edge inside the blur, the edge outside it, on top of it.
    let Some([inside, outside, on_top]) =
        colors(cx, scene, [(100.5, 90.), (98., 20.), (100., 130.)])
    else {
        return;
    };
    assert!(is_mixed(inside), "the edge behind the blur is sharp: {inside:?}");
    assert_eq!(outside, RED);
    assert_eq!(on_top, BLUE, "content painted after the blur is missing");
}

#[gpui::test]
fn a_blurred_element_is_drawn_softened_and_under_later_content(cx: &mut TestAppContext) {
    let scene = |root: Div| {
        root.child(square(150., 50., 100.).bg(crate::rgb(0xff0000)).blur(px(8.)))
            .child(square(190., 90., 20.).bg(crate::rgb(0x0000ff)))
    };
    let Some([middle, edge, on_top]) =
        colors(cx, scene, [(175., 75.), (150.5, 100.), (200., 100.)])
    else {
        return;
    };
    assert_eq!(middle, RED, "the blurred element is missing");
    assert!(is_mixed(edge), "its edge is sharp: {edge:?}");
    assert_eq!(on_top, BLUE, "content painted after the blur is missing");
}

/// What a group is painted into is its own, so a backdrop blur in one samples
/// the group, and what follows it still belongs to the group.
#[gpui::test]
fn a_backdrop_blur_inside_a_blurred_element_blurs_that_element(cx: &mut TestAppContext) {
    let scene = |root: Div| {
        root.child(
            square(120., 20., 160.)
                .bg(crate::white())
                .blur(px(1.))
                .child(square(0., 0., 80.).bg(crate::rgb(0xff0000)))
                .child(square(40., 40., 80.).backdrop_blur(px(8.)))
                .child(square(100., 100., 40.).bg(crate::rgb(0x0000ff))),
        )
    };
    let Some([behind, after]) = colors(cx, scene, [(200.5, 80.), (240., 140.)]) else {
        return;
    };
    assert!(is_mixed(behind), "the group's own content is sharp: {behind:?}");
    assert_eq!(after, BLUE, "content after the inner blur left the group");
}

/// Draw orders are shared by content that does not overlap, so what follows a
/// group must not get one that lies inside it.
#[gpui::test]
fn content_beside_an_earlier_blurred_element_stays_out_of_it(cx: &mut TestAppContext) {
    let scene = |root: Div| {
        root.child(square(200., 10., 40.).bg(crate::rgb(0x00ff00)).blur(px(2.)))
            .child(
                square(120., 100., 80.)
                    .bg(crate::rgb(0x00ff00))
                    .child(square(10., 10., 60.).bg(crate::rgb(0xff0000)))
                    .child(square(20., 20., 40.).bg(crate::rgb(0x0000ff))),
            )
    };
    let Some([outer, middle, top]) =
        colors(cx, scene, [(125., 105.), (135., 115.), (160., 140.)])
    else {
        return;
    };
    assert_eq!([outer, middle, top], [[0, 255, 0], RED, BLUE]);
}
