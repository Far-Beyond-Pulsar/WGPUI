use gpui::{prelude::*, *};

struct Buttons {
    activations: usize,
    show_command: bool,
    focus: FocusHandle,
}

impl Render for Buttons {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = format!("Activation count {}", self.activations);
        let button = if self.show_command {
            div()
                .id("command")
                .role(Role::Button)
                .aria_label("Run command")
                .child("Run command")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.activations += 1;
                    this.show_command = false;
                    cx.notify();
                }))
        } else {
            div()
                .id("restore")
                .role(Role::Button)
                .aria_label("Restore command")
                .child("Restore command")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_command = true;
                    cx.notify();
                }))
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .p_4()
            .bg(white())
            .text_color(black())
            .child(button.track_focus(&self.focus))
            .child(
                div()
                    .id("count")
                    .role(Role::Log)
                    .aria_label(status.clone())
                    .child(status),
            )
    }
}

fn main() {
    Application::new().run(|cx| {
        cx.open_window(WindowOptions::default(), |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                Buttons {
                    activations: 0,
                    show_command: true,
                    focus,
                }
            })
        })
        .expect("open accessibility example");
        cx.activate(true);
    });
}
