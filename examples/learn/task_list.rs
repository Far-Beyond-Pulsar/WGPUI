//! A small task list: state, layout, clicks, keyboard actions, a long list and
//! background work. The WGPUI guide (<https://pulsarnative.com/docs/wgpui>)
//! explains it piece by piece.
//!
//! Its tests run with
//! `cargo test --example task_list --features test-support`.

use gpui::{
    Animation, App, Application, Bounds, Context, EventEmitter, FocusHandle, KeyBinding,
    SharedString, Subscription, Task, Window, WindowBounds, WindowOptions, actions, div,
    ease_out_quint, prelude::*, px, rgb, size, uniform_list,
};
use std::time::Duration;

actions!(task_list, [AddTask, SelectNext, SelectPrevious, ToggleTask]);

struct TaskItem {
    title: SharedString,
    done: bool,
}

/// The data, which knows nothing of how it is shown.
struct TaskStore {
    tasks: Vec<TaskItem>,
}

/// A task was finished.
struct TaskFinished(SharedString);

impl EventEmitter<TaskFinished> for TaskStore {}

impl TaskStore {
    fn add(&mut self, title: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.tasks.push(TaskItem {
            title: title.into(),
            done: false,
        });
        cx.notify();
    }

    fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.get_mut(index) else {
            return;
        };
        task.done = !task.done;
        if task.done {
            cx.emit(TaskFinished(task.title.clone()));
        }
        cx.notify();
    }
}

/// A button, made anew each time its parent is rendered.
#[derive(IntoElement)]
struct Button {
    label: SharedString,
    on_click: Box<dyn Fn(&mut Window, &mut App)>,
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .id(self.label.clone())
            .px_3()
            .py_1()
            .rounded_md()
            .bg(rgb(0x313244))
            .hover(|style| style.bg(rgb(0x45475a)))
            .transition(Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint()))
            .cursor_pointer()
            .on_click(move |_event, window, cx| (self.on_click)(window, cx))
            .child(self.label)
    }
}

/// The window's view of a [`TaskStore`].
struct TaskList {
    store: gpui::Entity<TaskStore>,
    selected: usize,
    status: SharedString,
    focus_handle: FocusHandle,
    loading: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl TaskList {
    fn new(store: gpui::Entity<TaskStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let subscriptions = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.subscribe(&store, |this, _, event: &TaskFinished, _| {
                this.status = format!("Finished: {}", event.0).into();
            }),
        ];
        Self {
            store,
            selected: 0,
            status: "Nothing finished yet".into(),
            focus_handle,
            loading: None,
            _subscriptions: subscriptions,
        }
    }

    fn add_task(&mut self, _: &AddTask, _window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            let number = store.tasks.len() + 1;
            store.add(format!("Task {number}"), cx);
        });
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let last = self.store.read(cx).tasks.len().saturating_sub(1);
        self.selected = (self.selected + 1).min(last);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = self.selected.saturating_sub(1);
        cx.notify();
    }

    fn toggle_task(&mut self, _: &ToggleTask, _window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected;
        self.store.update(cx, |store, cx| store.toggle(selected, cx));
    }

    /// Makes many tasks on another thread, then adds them.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.loading = Some(cx.spawn(async move |this, cx| {
            let titles = cx
                .background_spawn(async {
                    (1..=10_000)
                        .map(|number| format!("Loaded task {number}"))
                        .collect::<Vec<_>>()
                })
                .await;
            // An error means that the window was closed in the meantime.
            this.update(cx, |this, cx| {
                this.loading = None;
                this.store.update(cx, |store, cx| {
                    for title in titles {
                        store.add(title, cx);
                    }
                });
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

impl Render for TaskList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.store.read(cx).tasks.len();
        let view = cx.entity();

        div()
            .key_context("TaskList")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::add_task))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::toggle_task))
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().text_xl().child(format!("{count} tasks")))
                    .when(self.loading.is_some(), |row| row.child("Loading"))
                    .child(Button {
                        label: "Add".into(),
                        on_click: Box::new(|window, cx| {
                            window.dispatch_action(Box::new(AddTask), cx)
                        }),
                    })
                    .child(Button {
                        label: "Load".into(),
                        on_click: Box::new(move |_window, cx| {
                            view.update(cx, |this, cx| this.load(cx))
                        }),
                    }),
            )
            .child(
                uniform_list(
                    "tasks",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                        let store = this.store.read(cx);
                        range
                            .map(|index| {
                                let task = &store.tasks[index];
                                div()
                                    .id(index)
                                    .w_full()
                                    .h(px(28.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(index == this.selected, |row| row.bg(rgb(0x313244)))
                                    .when(task.done, |row| row.text_color(rgb(0x6c7086)))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.selected = index;
                                        this.store.update(cx, |store, cx| store.toggle(index, cx));
                                        cx.notify();
                                    }))
                                    .child(if task.done { "[x]" } else { "[ ]" })
                                    .child(task.title.clone())
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1(),
            )
            .child(div().text_sm().child(self.status.clone()))
    }
}

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("n", AddTask, Some("TaskList")),
        KeyBinding::new("down", SelectNext, Some("TaskList")),
        KeyBinding::new("up", SelectPrevious, Some("TaskList")),
        KeyBinding::new("space", ToggleTask, Some("TaskList")),
    ]);
}

fn main() {
    Application::new().run(|cx: &mut App| {
        bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(480.), px(480.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                let store = cx.new(|_| TaskStore { tasks: Vec::new() });
                cx.new(|cx| TaskList::new(store, window, cx))
            },
        );
        if let Err(error) = opened {
            eprintln!("Could not open the window: {error}");
            cx.quit();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    fn open(cx: &mut TestAppContext) -> (Entity<TaskList>, &mut VisualTestContext) {
        cx.update(bind_keys);
        cx.add_window_view(|window, cx| {
            let store = cx.new(|_| TaskStore { tasks: Vec::new() });
            TaskList::new(store, window, cx)
        })
    }

    #[gpui::test]
    fn keys_add_and_finish_a_task(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);

        cx.simulate_keystrokes("n n down space");

        view.read_with(cx, |view, cx| {
            let done: Vec<bool> = view.store.read(cx).tasks.iter().map(|t| t.done).collect();
            assert_eq!(done, [false, true]);
            assert_eq!(view.status, "Finished: Task 2");
        });
    }

    #[gpui::test]
    fn loading_adds_the_tasks(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);

        view.update(cx, |view, cx| view.load(cx));
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            assert_eq!(view.store.read(cx).tasks.len(), 10_000);
            assert!(view.loading.is_none());
        });
    }
}
