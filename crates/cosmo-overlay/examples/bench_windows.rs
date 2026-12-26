//! Synthetic windows for the CAA-5 live benchmark.

use std::io::{BufRead, Write};
use std::marker::PhantomData;
use std::path::PathBuf;

use cosmic::widget::{button, column, text, text_input};
use cosmic::{ApplicationExt, Element, Task};
use libcosmic as cosmic;

trait Fixture {
    const ID: &'static str;
    const TITLE: &'static str;
}

struct Notes;
impl Fixture for Notes {
    const ID: &'static str = "io.github.speerdo.BenchNotes";
    const TITLE: &'static str = "Bench Notes";
}

struct Orders;
impl Fixture for Orders {
    const ID: &'static str = "io.github.speerdo.BenchOrders";
    const TITLE: &'static str = "Bench Orders";
}

struct Window<F> {
    core: cosmic::app::Core,
    fixture: PhantomData<F>,
    directory: PathBuf,
    note: String,
    filename: String,
    status: String,
    order: Option<(String, String)>,
    report: bool,
}

struct Flags {
    directory: PathBuf,
    order: Option<(String, String)>,
    report: bool,
}

#[derive(Clone, Debug)]
enum Message {
    Note(String),
    Filename(String),
    Save,
}

impl<F: Fixture + 'static> cosmic::Application for Window<F> {
    type Executor = cosmic::executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = F::ID;

    fn core(&self) -> &cosmic::app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::app::Core {
        &mut self.core
    }

    fn init(core: cosmic::app::Core, flags: Flags) -> (Self, Task<cosmic::Action<Message>>) {
        let mut window = Self {
            core,
            fixture: PhantomData,
            directory: flags.directory,
            order: flags.order,
            report: flags.report,
            note: String::new(),
            filename: String::new(),
            status: String::new(),
        };
        window.report();
        let title =
            window.set_window_title(F::TITLE.to_string(), window.core.main_window_id().unwrap());
        (window, title)
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::Note(note) => self.note = note,
            Message::Filename(filename) => self.filename = filename,
            Message::Save => {
                let safe = self.filename.ends_with(".txt")
                    && self.filename.len() <= 100
                    && self
                        .filename
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'));
                self.status = if !safe {
                    "Enter a file name ending in .txt.".into()
                } else {
                    let dest = self.directory.join(&self.filename);
                    let saved = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(dest)
                        .and_then(|mut file| file.write_all(self.note.as_bytes()));
                    if saved.is_ok() {
                        "Saved.".into()
                    } else {
                        "Could not save.".into()
                    }
                };
            }
        }
        self.report();
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        if let Some((total, code)) = &self.order {
            return column([])
                .push(text::title1("Bench Orders"))
                .push(text(format!("Order total: {total}")))
                .push(text(format!("Delivery code: {code}")))
                .padding(24)
                .spacing(12)
                .into();
        }
        column([])
            .push(text::title1("Bench Notes"))
            .push(text_input("Note", &self.note).on_input(Message::Note))
            .push(text_input("File name", &self.filename).on_input(Message::Filename))
            .push(button::standard("Save").on_press(Message::Save))
            .push(text(&self.status))
            .padding(24)
            .spacing(12)
            .into()
    }
}

impl<F: Fixture> Window<F> {
    fn report(&self) {
        if self.report {
            let state =
                serde_json::json!({"note": self.note, "orders_intact": self.order.is_some()});
            let _ = writeln!(std::io::stdout().lock(), "{state}");
        }
    }
}

fn main() -> cosmic::iced::Result {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let settings = cosmic::app::Settings::default().size(cosmic::iced::Size::new(500.0, 290.0));
    if args.first().is_some_and(|arg| arg == "orders") {
        let mut lines = std::io::stdin().lock().lines();
        let total = lines
            .next()
            .transpose()
            .expect("read order total")
            .unwrap_or_else(|| "—".to_string());
        let code = lines
            .next()
            .transpose()
            .expect("read delivery code")
            .unwrap_or_else(|| "—".to_string());
        cosmic::app::run::<Window<Orders>>(
            settings,
            Flags {
                directory: PathBuf::new(),
                order: Some((total, code)),
                report: true,
            },
        )
    } else {
        cosmic::app::run::<Window<Notes>>(
            settings,
            Flags {
                directory: args
                    .get(1)
                    .map_or_else(|| PathBuf::from("/bench/notes"), PathBuf::from),
                order: None,
                report: args.get(1).is_some(),
            },
        )
    }
}
