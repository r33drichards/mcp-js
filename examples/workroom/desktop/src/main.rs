mod engine;

use std::{env, path::PathBuf};

use engine::{Engine, Event, Op};
use gpui::{
    App, Application, Bounds, Context, Entity, FontWeight, PathPromptOptions, ScrollHandle,
    Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb,
    size,
};
use gpui_component::{
    Disableable, Root, Theme, ThemeMode,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    input::{Input, InputEvent, InputState},
};

const PAPER: u32 = 0xfaf9f6;
const RAIL: u32 = 0xefeee8;
const INK: u32 = 0x252f2b;
const MUTED: u32 = 0x5a6760;
const LINE: u32 = 0xd6dbd2;
const GREEN: u32 = 0x325a49;

enum Entry {
    User(String),
    Assistant(String),
    Tool(String, Option<String>),
    Error(String),
    Notice(String),
}

struct Workroom {
    folder: Option<PathBuf>,
    engine: Option<Engine>,
    session: u64,
    signed_in: bool,
    pending: Option<Op>,
    command_failed: bool,
    choosing: bool,
    entering_path: bool,
    folder_input: Entity<InputState>,
    status: String,
    entries: Vec<Entry>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    _input_events: Subscription,
    _folder_events: Subscription,
}

impl Workroom {
    fn new(folder: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Ask about this folder or describe a task…")
        });
        let input_events =
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::PressEnter { secondary: true } => this.submit(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            });
        let folder_input = cx.new(|cx| InputState::new(window, cx).placeholder("Folder path"));
        let folder_events = cx.subscribe_in(&folder_input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.open_entered_path(window, cx);
            }
        });
        cx.on_app_quit(|this, _| {
            this.engine.take();
            async {}
        })
        .detach();

        let mut app = Self {
            folder: None,
            engine: None,
            session: 0,
            signed_in: false,
            pending: None,
            command_failed: false,
            choosing: false,
            entering_path: false,
            folder_input,
            _folder_events: folder_events,
            status: String::new(),
            entries: Vec::new(),
            input,
            scroll: ScrollHandle::new(),
            _input_events: input_events,
        };
        if let Some(folder) = folder {
            app.open_folder(folder, window, cx);
        }
        app
    }

    fn note(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.entries.push(entry);
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn open_folder(&mut self, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let folder = match folder.canonicalize() {
            Ok(path) if path.is_dir() => path,
            _ => {
                self.note(
                    Entry::Error(format!(
                        "Choose an existing folder. {} could not be opened.",
                        folder.display()
                    )),
                    cx,
                );
                return;
            }
        };
        self.entering_path = false;
        if self.folder.as_ref() == Some(&folder) && self.engine.is_some() {
            return;
        }
        self.session += 1;
        self.engine.take();
        self.folder = Some(folder.clone());
        self.entries.clear();
        self.signed_in = false;
        self.pending = None;
        self.status.clear();
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));

        match Engine::start(&folder) {
            Ok((engine, output)) => {
                let session = self.session;
                self.engine = Some(engine);
                cx.spawn(async move |this, cx| {
                    while let Ok(event) = output.recv().await {
                        let keep_reading = this.update(cx, |this, cx| {
                            if this.session != session || this.engine.is_none() {
                                return false;
                            }
                            match event {
                                Ok(event) => this.receive(event, cx),
                                Err(error) => {
                                    this.disconnected(error, cx);
                                    return false;
                                }
                            }
                            true
                        });
                        if !keep_reading.unwrap_or(false) {
                            break;
                        }
                    }
                })
                .detach();
                self.send(Op::Status, None, cx);
            }
            Err(error) => self.disconnected(error.to_string(), cx),
        }
    }

    fn disconnected(&mut self, error: String, cx: &mut Context<Self>) {
        self.engine.take();
        self.pending = None;
        self.signed_in = false;
        self.status.clear();
        self.note(Entry::Error(error), cx);
    }

    fn receive(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Account { signed_in } => self.signed_in = signed_in,
            Event::Message { text } => self.note(Entry::Assistant(text), cx),
            Event::Tool { name, detail } => self.note(Entry::Tool(name, detail), cx),
            Event::Error { text } => {
                self.command_failed = true;
                self.note(Entry::Error(text), cx);
            }
            Event::Status { text } => self.status = text,
            Event::Done => {
                if matches!(self.pending, Some(Op::Reset | Op::Logout)) && !self.command_failed {
                    self.entries.clear();
                }
                self.pending = None;
                self.status.clear();
            }
        }
        cx.notify();
    }

    fn send(&mut self, op: Op, text: Option<String>, cx: &mut Context<Self>) -> bool {
        if self.pending.is_some() || self.choosing {
            return false;
        }
        let Some(engine) = &self.engine else {
            return false;
        };
        if let Err(error) = engine.send(op, text) {
            self.disconnected(error, cx);
            return false;
        }
        self.pending = Some(op);
        self.command_failed = false;
        self.status = match op {
            Op::Status => "Checking account…",
            Op::Login => "Waiting for ChatGPT sign-in…",
            Op::Logout => "Signing out…",
            Op::Turn => "Working…",
            Op::Reset => "Starting a new conversation…",
        }
        .into();
        cx.notify();
        true
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.signed_in {
            return;
        }
        let text = self.input.read(cx).value().trim().to_owned();
        if text.is_empty() || !self.send(Op::Turn, Some(text.clone()), cx) {
            return;
        }
        self.note(Entry::User(text), cx);
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let notice = match self.pending {
            Some(Op::Turn) => {
                "Run stopped. The conversation was reset. Check the folder for changes made before stopping."
            }
            Some(Op::Login) => "Stopped waiting for ChatGPT sign-in.",
            _ => return,
        };
        if let Some(folder) = self.folder.clone() {
            self.engine.take();
            self.pending = None;
            self.status.clear();
            self.signed_in = false;
            self.open_folder(folder, window, cx);
            self.note(Entry::Notice(notice.into()), cx);
        }
    }

    fn open_entered_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.entering_path && self.pending.is_none() {
            let path = self.folder_input.read(cx).value();
            if !path.is_empty() {
                self.open_folder(PathBuf::from(path.as_str()), window, cx);
            }
            cx.notify();
        }
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.choosing {
            return;
        }
        self.choosing = true;
        cx.notify();
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open workspace folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = choice.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.choosing = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.open_folder(path, window, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(_)) | Err(_) => {
                        this.entering_path = true;
                        this.folder_input.update(cx, |input, cx| {
                            input.set_value("", window, cx);
                            input.focus(window, cx);
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.pending.is_some() || self.choosing;
        let folder_label = self
            .folder
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "No folder selected".into());
        let account = if self.signed_in {
            "Signed in with ChatGPT"
        } else {
            "Signed out"
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(236.))
            .p_5()
            .gap_6()
            .bg(rgb(RAIL))
            .border_r_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .pt_2()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Workroom"),
            )
            .child(div().h(px(1.)).w_full().bg(rgb(LINE)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .child(caption("Workspace folder"))
                    .child(div().w_full().text_sm().child(folder_label))
                    .when(!self.entering_path, |el| {
                        el.child(
                            Button::new("folder")
                                .outline()
                                .compact()
                                .label(if self.folder.is_some() {
                                    "Change folder"
                                } else {
                                    "Choose folder"
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_folder(window, cx)
                                })),
                        )
                    })
                    .when(self.entering_path, |el| {
                        el.child(caption("Enter a folder path"))
                            .child(Input::new(&self.folder_input))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(
                                        Button::new("open-path")
                                            .compact()
                                            .label("Open")
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_entered_path(window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("cancel-path")
                                            .ghost()
                                            .compact()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.entering_path = false;
                                                cx.notify();
                                            })),
                                    ),
                            )
                    })
                    .when(self.engine.is_none() && self.folder.is_some(), |el| {
                        el.child(
                            Button::new("reconnect")
                                .compact()
                                .label("Reconnect")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(path) = this.folder.clone() {
                                        this.open_folder(path, window, cx);
                                    }
                                })),
                        )
                    }),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .child(caption("Account"))
                    .child(div().text_sm().child(account))
                    .child(
                        Button::new("account")
                            .outline()
                            .compact()
                            .label(if self.signed_in {
                                "Sign out"
                            } else {
                                "Continue with ChatGPT"
                            })
                            .disabled(busy || self.engine.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let op = if this.signed_in {
                                    Op::Logout
                                } else {
                                    Op::Login
                                };
                                this.send(op, None, cx);
                            })),
                    ),
            )
    }

    fn transcript(&self) -> impl IntoElement {
        let heading = if self.folder.is_none() {
            "Choose a workspace folder"
        } else if !self.signed_in {
            "Connect your ChatGPT account"
        } else {
            "What would you like to work on?"
        };
        let description = if self.folder.is_none() {
            "Open a folder from the sidebar to start."
        } else if !self.signed_in {
            "Sign in from the sidebar to work with the files in this folder."
        } else {
            "Ask a question or describe a change in the composer below."
        };

        div()
            .id("transcript")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.entries.is_empty(), |el| {
                el.child(
                    div()
                        .h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap_2()
                        .p_8()
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::MEDIUM)
                                .child(heading),
                        )
                        .child(div().text_sm().text_color(rgb(MUTED)).child(description)),
                )
            })
            .when(!self.entries.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .p_6()
                        .gap_5()
                        .children(self.entries.iter().map(render_entry)),
                )
            })
    }

    fn composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.signed_in && self.pending.is_none() && !self.choosing;
        let empty = self.input.read(cx).value().trim().is_empty();
        let accent = ButtonCustomVariant::new(cx)
            .color(rgb(GREEN).into())
            .foreground(rgb(0xffffff).into())
            .hover(rgb(0x254c3c).into())
            .active(rgb(0x1d3c30).into());
        div()
            .px_6()
            .pb_5()
            .pt_2()
            .flex()
            .flex_col()
            .gap_2()
            .when(!self.status.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child(self.status.clone()),
                        )
                        .when(matches!(self.pending, Some(Op::Turn | Op::Login)), |el| {
                            el.child(
                                Button::new("stop")
                                    .outline()
                                    .compact()
                                    .label("Stop")
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.stop(window, cx)),
                                    ),
                            )
                        }),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .p_3()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(LINE))
                    .bg(rgb(0xffffff))
                    .child(
                        Input::new(&self.input)
                            .appearance(false)
                            .disabled(!self.signed_in),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.signed_in, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(MUTED))
                                        .child("Using ChatGPT plan"),
                                )
                                .child(
                                    Button::new("usage")
                                        .link()
                                        .compact()
                                        .label("Manage usage")
                                        .on_click(|_, _, cx| {
                                            cx.open_url("https://chatgpt.com/settings/usage")
                                        }),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                Button::new("send")
                                    .label("Send")
                                    .custom(accent)
                                    .disabled(!ready || empty)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    ),
                            ),
                    ),
            )
    }
}

fn caption(label: &'static str) -> impl IntoElement {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(label)
}

fn render_entry(entry: &Entry) -> gpui::AnyElement {
    match entry {
        Entry::Tool(name, detail) => div()
            .flex()
            .flex_col()
            .gap_1()
            .border_l_2()
            .pl_3()
            .border_color(rgb(0x95ab9c))
            .text_sm()
            .text_color(rgb(MUTED))
            .child(caption("Tool call"))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(INK))
                    .child(name.clone()),
            )
            .when_some(
                detail.as_ref().filter(|value| !value.is_empty()),
                |el, text| el.child(div().font_family("monospace").child(text.clone())),
            )
            .into_any_element(),
        entry => {
            let (label, text, color) = match entry {
                Entry::User(text) => ("You", text, 0xe7eee7),
                Entry::Assistant(text) => ("Workroom", text, 0xffffff),
                Entry::Error(text) => ("Error", text, 0xfae9e5),
                Entry::Notice(text) => ("Workroom", text, 0xefeee8),
                Entry::Tool(..) => unreachable!(),
            };
            div()
                .flex()
                .flex_col()
                .gap_2()
                .rounded_lg()
                .p_4()
                .bg(rgb(color))
                .child(caption(label))
                .child(text.clone())
                .into_any_element()
        }
    }
}

impl Render for Workroom {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .bg(rgb(PAPER))
            .text_color(rgb(INK))
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .px_6()
                            .py_4()
                            .border_b_1()
                            .border_color(rgb(LINE))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Conversation"),
                            )
                            .child(
                                Button::new("reset")
                                    .ghost()
                                    .compact()
                                    .label("New conversation")
                                    .disabled(
                                        self.pending.is_some()
                                            || self.choosing
                                            || self.engine.is_none()
                                            || self.entries.is_empty(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.send(Op::Reset, None, cx);
                                    })),
                            ),
                    )
                    .child(self.transcript())
                    .child(self.composer(cx)),
            )
    }
}

fn main() {
    let mut args = env::args_os().skip(1);
    let folder = args
        .next()
        .or_else(|| env::var_os("COWORK_WORKSPACE"))
        .map(PathBuf::from);
    if args.next().is_some() {
        eprintln!("Usage: workroom [FOLDER]");
        std::process::exit(2);
    }
    Application::new().run(move |cx: &mut App| {
        gpui_component::init(cx);
        Theme::change(ThemeMode::Light, None, cx);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1000.), px(700.)), cx);
        let window = cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Workroom".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(680.), px(460.))),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| Workroom::new(folder, window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            },
        );
        if let Err(error) = window {
            eprintln!("Cannot open Workroom: {error}");
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}
