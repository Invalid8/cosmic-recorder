//! COSMIC panel applet for Cosmic Recorder: pinnable into the top panel like
//! any other applet (Settings → Desktop → Panel → Configure applets). The
//! button opens a popup with recorder actions; the actions talk to the main
//! `cosmic-recorder` binary (start/toggle via `--record`, stop via `--stop`).

use cosmic::Element;
use cosmic::app::{Core, Task};
use cosmic::iced::Rectangle;
use cosmic::iced::core::window;
use cosmic::iced::window::Id;
use cosmic::surface::action::{app_popup, destroy_popup};
use cosmic::widget::{column, text};

fn main() -> cosmic::iced::Result {
    cosmic::applet::run::<Applet>(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    ToggleRecord,
    Stop,
    Open,
}

/// Where the recorder binary is.
///
/// Prefer the one installed beside this applet: the panel launches applets
/// with its own environment, which need not include `~/.local/bin`, so
/// resolving purely through `PATH` makes every button silently do nothing on
/// a user-local install. Falls back to `PATH` for a system install.
fn recorder_binary() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("cosmic-recorder")))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("cosmic-recorder"))
}

impl Action {
    fn spawn(self) {
        let args: &[&str] = match self {
            Action::ToggleRecord => &["--record"],
            Action::Stop => &["--stop"],
            Action::Open => &[],
        };
        // Reaped rather than left as a zombie: these processes exit almost
        // immediately, having signalled the running recorder.
        if let Ok(mut child) = std::process::Command::new(recorder_binary())
            .args(args)
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[derive(Default)]
struct Applet {
    core: Core,
    popup: Option<Id>,
}

#[derive(Clone, Debug)]
enum Message {
    PopupClosed(Id),
    Run(Action),
    Surface(cosmic::surface::Action),
}

impl cosmic::Application for Applet {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = "io.github.cosmic_recorder.Applet";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: ()) -> (Self, Task<Message>) {
        (Self { core, popup: None }, Task::none())
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::PopupClosed(id) => {
                if self.popup == Some(id) {
                    self.popup = None;
                }
            }
            Message::Run(action) => {
                action.spawn();
                if let Some(id) = self.popup.take() {
                    return cosmic::task::message(cosmic::Action::Cosmic(
                        cosmic::app::Action::Surface(destroy_popup(id)),
                    ));
                }
            }
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Cosmic(
                    cosmic::app::Action::Surface(action),
                ));
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let open_popup = self.popup;
        self.core
            .applet
            .icon_button("media-record-symbolic")
            .on_press_with_rectangle(move |offset, bounds| {
                if let Some(id) = open_popup {
                    Message::Surface(destroy_popup(id))
                } else {
                    Message::Surface(app_popup::<Applet>(
                        |_| Default::default(),
                        move |state: &mut Applet| {
                            let new_id = Id::unique();
                            state.popup = Some(new_id);
                            let mut settings = state.core.applet.get_popup_settings(
                                state.core.main_window_id().unwrap(),
                                new_id,
                                None,
                                None,
                                None,
                            );
                            settings.positioner.anchor_rect = Rectangle {
                                x: (bounds.x - offset.x) as i32,
                                y: (bounds.y - offset.y) as i32,
                                width: bounds.width as i32,
                                height: bounds.height as i32,
                            };
                            settings
                        },
                        Some(Box::new(|state: &Applet| {
                            let rows = column(vec![
                                cosmic::applet::menu_button(text::body("Start / stop recording"))
                                    .on_press(Message::Run(Action::ToggleRecord))
                                    .into(),
                                cosmic::applet::menu_button(text::body("Stop recording"))
                                    .on_press(Message::Run(Action::Stop))
                                    .into(),
                                cosmic::applet::menu_button(text::body("Open recorder"))
                                    .on_press(Message::Run(Action::Open))
                                    .into(),
                            ]);
                            Element::from(state.core.applet.popup_container(rows))
                                .map(cosmic::Action::App)
                        })),
                    ))
                }
            })
            .into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        "".into()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}
