//! The editor has its own surface and socket. Local drafts never cross
//! the socket until Enter/Send, after the layer reports destruction.
use super::*;
use cosmic::iced::platform_specific::shell::commands::layer_surface::set_keyboard_interactivity;
use cosmic::iced::{Event, event, keyboard};
use cosmo_ipc::{Command, PromptNotice, Redacted, Request};
use futures::{SinkExt, channel::mpsc::Sender};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::mpsc,
};

use tokio::time::{Duration, Instant};

pub(super) enum Outbound {
    Closing(Instant),
    Reply(Request),
}
type Channel = mpsc::UnboundedSender<Outbound>;
type Task = cosmic::Task<cosmic::Action<Message>>;
#[derive(Clone, Debug)]
pub(super) enum Action {
    Notice(PromptNotice, Channel),
    Disconnected,
    Focus(window::Id),
    Edit(window::Id, Redacted),
    Close(window::Id, Exit),
    Gone(window::Id),
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Exit {
    Send,
    Keep,
    Discard,
}

fn msg(action: Action) -> Message {
    Message::Typing(action)
}
pub(super) fn subscription() -> Subscription<Message> {
    use event::wayland::{Event::Layer, LayerEvent};
    Subscription::batch([
        Subscription::run(connection),
        event::listen_with(|e, _, id| {
            Some(msg(match e {
                Event::PlatformSpecific(event::PlatformSpecific::Wayland(Layer(
                    layer,
                    _,
                    surface,
                ))) => match layer {
                    LayerEvent::Focused => Action::Focus(surface),
                    LayerEvent::Unfocused => Action::Close(surface, Exit::Keep),
                    LayerEvent::Done => Action::Gone(surface),
                },
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => Action::Close(id, Exit::Discard),
                _ => return None,
            }))
        }),
    ])
}

fn connection() -> impl futures::Stream<Item = Message> {
    cosmic::iced::stream::channel(8, |mut out: Sender<Message>| async move {
        loop {
            let _ = connected(&mut out).await;
            if out.send(msg(Action::Disconnected)).await.is_err() {
                return;
            }
            tokio::time::sleep(cosmo_ipc::client::RETRY).await;
        }
    })
}
async fn connected(out: &mut Sender<Message>) -> std::io::Result<()> {
    let stream = UnixStream::connect(cosmo_ipc::socket_path()).await?;
    session(stream, out).await
}
async fn session(stream: UnixStream, out: &mut Sender<Message>) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    // UI handles belong to this connection only. Never replay across a restart.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = tx.send(Outbound::Reply(Request {
        id: 0,
        cmd: Command::WatchPrompt,
    }));
    let mut closing = None;
    loop {
        tokio::select! {
            biased;
            // Use an absolute deadline so a late Done cannot send the
            // text even when both messages were queued together.
            _ = async {
                if let Some(at) = closing {
                    tokio::time::sleep_until(at).await;
                }
            }, if closing.is_some() => return Ok(()),
            Some(action) = rx.recv() => {
                let request = match action {
                    Outbound::Closing(at) => { closing = Some(at); continue; }
                    Outbound::Reply(req) => req,
                };
                if closing.take().is_some_and(|at| Instant::now() >= at) { return Ok(()) }
                let mut line = serde_json::to_vec(&request)?;
                line.push(b'\n');
                write.write_all(&line).await?;
            }
            line = lines.next_line() => {
                let Some(line) = line? else {return Ok(())};
                // A broadcast may have been queued before WatchPrompt arrived.
                if let Ok(n) = serde_json::from_str::<PromptNotice>(&line) {
                    if out.send(msg(Action::Notice(n, tx.clone()))).await.is_err() {
                        return Ok(())
                    }
                } else if serde_json::from_str::<serde_json::Value>(&line)?["kind"] != "event" {
                    return Ok(())
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Editor {
    draft: Redacted,
    open: Option<Form>,
}
struct Form {
    surface: window::Id,
    id: u64,
    channel: Channel,
    target: Option<String>,
    retry: Option<String>,
    restored: bool,
    exit: Option<Exit>,
}
fn field() -> widget::Id {
    widget::Id::new("cosmo-prompt-input")
}
impl Editor {
    pub fn surface(&self) -> Option<window::Id> {
        self.open.as_ref().map(|f| f.surface)
    }
    pub fn update(&mut self, action: Action) -> Task {
        match action {
            Action::Notice(PromptNotice::Show { id, target, retry }, channel) => {
                let surface = window::Id::unique();
                self.open = Some(Form {
                    surface,
                    id,
                    channel,
                    target,
                    retry,
                    restored: !self.draft.0.is_empty(),
                    exit: None,
                });
                return layer(surface, true);
            }
            Action::Disconnected => {
                self.draft = Redacted::default();
                if let Some(form) = self.open.take() {
                    return cosmic::surface::surface_task(
                        cosmic::surface::action::destroy_layer_shell(form.surface),
                    );
                }
            }
            Action::Notice(PromptNotice::Clear, _) => {
                self.draft = Redacted::default();
                if let Some(form) = self.open.as_mut() {
                    if form.exit.is_some() {
                        form.exit = Some(Exit::Discard)
                    } else {
                        let id = form.surface;
                        return self.update(Action::Close(id, Exit::Discard));
                    }
                }
            }
            Action::Focus(id) if self.surface() == Some(id) => {
                // Grab only long enough to receive keyboard entry from a
                // shortcut. Return to click-away semantics immediately.
                return Task::batch([
                    set_keyboard_interactivity(id, KeyboardInteractivity::OnDemand),
                    widget::text_input::focus(field()),
                ]);
            }
            Action::Edit(id, value) if self.editable(id) => self.draft = value,
            Action::Close(id, exit) if self.editable(id) => {
                if exit == Exit::Send && self.draft.0.trim().is_empty() {
                    return Task::none();
                }
                if exit == Exit::Discard {
                    self.draft = Redacted::default()
                }
                let form = self.open.as_mut().unwrap();
                form.exit = Some(exit);
                let _ = form
                    .channel
                    .send(Outbound::Closing(Instant::now() + Duration::from_secs(2)));
                return cosmic::surface::surface_task(
                    cosmic::surface::action::destroy_layer_shell(id),
                );
            }
            Action::Gone(id) if self.surface() == Some(id) => {
                let form = self.open.take().unwrap();
                let cmd = if form.exit == Some(Exit::Send) {
                    Command::Say {
                        text: self.draft.0.clone(),
                    }
                } else {
                    Command::ClosePrompt
                };
                if form
                    .channel
                    .send(Outbound::Reply(Request { id: form.id, cmd }))
                    .is_err()
                {
                    self.draft = Redacted::default()
                }
            }
            _ => {}
        }
        Task::none()
    }
    fn editable(&self, id: window::Id) -> bool {
        self.open
            .as_ref()
            .is_some_and(|f| f.surface == id && f.exit.is_none())
    }
    pub fn view(&self, id: window::Id) -> Element<'_, Message> {
        let form = self.open.as_ref().unwrap();
        let title = if form.retry.is_some() {
            "Nothing sent"
        } else if form.restored {
            "Draft restored"
        } else {
            "Type to Cosmo"
        };
        let target = match form.target.as_deref() {
            Some("") => "Original window",
            Some(app) => app,
            None => "No window targeted",
        };
        let send = msg(Action::Close(id, Exit::Send));
        let mut card = Column::new().spacing(8).push(
            Row::new()
                .align_y(Alignment::Center)
                .push(text::title4(title).width(Length::Fill))
                .push(
                    button::icon(widget::icon::from_name("window-close-symbolic"))
                        .on_press(msg(Action::Close(id, Exit::Discard))),
                ),
        );
        if let Some(reason) = &form.retry {
            card = card.push(text::body(reason.clone()))
        }
        let input = widget::text_input("Ask Cosmo", self.draft.0.as_str())
            .id(field())
            .on_input(move |s| msg(Action::Edit(id, Redacted(s))))
            .on_submit(move |_| msg(Action::Close(id, Exit::Send)));
        card = card
            .push(
                Row::new()
                    .align_y(Alignment::Center)
                    .spacing(8)
                    .push(input.width(Length::Fill))
                    .push(
                        button::suggested(if form.retry.is_some() {
                            "Retry ↵"
                        } else {
                            "Send ↵"
                        })
                        .on_press(send),
                    ),
            )
            .push(text::caption(format!(
                "{target}   ·   Esc to discard   ·   Click away to keep draft"
            )));
        let content = container(card)
            .padding(16)
            .width(Length::Fixed(WIDTH as f32))
            .class(cosmic::theme::Container::Card);
        widget::autosize::autosize(content, widget::Id::new("cosmo-typing")).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(editor: &mut Editor, action: Action) {
        drop(editor.update(action));
    }
    fn show(editor: &mut Editor, channel: &Channel, id: u64, retry: Option<String>) -> window::Id {
        apply(
            editor,
            Action::Notice(
                PromptNotice::Show {
                    id,
                    target: None,
                    retry,
                },
                channel.clone(),
            ),
        );
        editor.surface().unwrap()
    }
    fn type_in(editor: &mut Editor, id: window::Id, value: &str) {
        apply(editor, Action::Edit(id, Redacted(value.into())))
    }
    #[test]
    fn send_once_after_unmap_and_keep_text_for_retry() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut editor = Editor::default();
        let id = show(&mut editor, &tx, 1, None);
        type_in(&mut editor, id, "   ");
        apply(&mut editor, Action::Close(id, Exit::Send));
        assert!(editor.editable(id));
        type_in(&mut editor, id, "Open Firefox");
        for exit in [Exit::Send, Exit::Send, Exit::Keep] {
            apply(&mut editor, Action::Close(id, exit));
        }
        assert!(matches!(rx.try_recv(), Ok(Outbound::Closing(_))));
        assert!(rx.try_recv().is_err());
        apply(&mut editor, Action::Gone(id));
        let fresh = show(&mut editor, &tx, 2, Some("Focus didn’t return".into()));
        apply(&mut editor, Action::Gone(id));
        assert!(
            matches!(rx.try_recv().unwrap(),Outbound::Reply(Request{id:1,cmd:Command::Say{text}}) if text=="Open Firefox")
        );
        assert!(rx.try_recv().is_err());
        assert!(editor.editable(fresh));
        assert_eq!(editor.draft.0, "Open Firefox");
    }
    #[test]
    fn click_away_restores_but_escape_or_close_discards() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut editor = Editor::default();
        for (seq, exit) in [(1, Exit::Keep), (2, Exit::Discard)] {
            let id = show(&mut editor, &tx, seq, None);
            if seq == 1 {
                type_in(&mut editor, id, "draft")
            } else {
                assert_eq!(editor.draft.0, "draft");
                assert!(editor.open.as_ref().unwrap().restored)
            }
            apply(&mut editor, Action::Close(id, exit));
            apply(&mut editor, Action::Gone(id));
            assert!(matches!(rx.try_recv(), Ok(Outbound::Closing(_))));
            assert!(matches!(
                rx.try_recv(),
                Ok(Outbound::Reply(Request {
                    cmd: Command::ClosePrompt,
                    ..
                }))
            ));
        }
        assert!(editor.draft.0.is_empty());
    }
    #[test]
    fn lock_sleep_or_disconnect_clears_even_hidden_or_submitting() {
        for exit in [None, Some(Exit::Keep), Some(Exit::Send)] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut editor = Editor::default();
            let id = show(&mut editor, &tx, 1, None);
            type_in(&mut editor, id, "draft");
            if let Some(exit) = exit {
                apply(&mut editor, Action::Close(id, exit))
            }
            if exit == Some(Exit::Keep) {
                apply(&mut editor, Action::Gone(id))
            }
            apply(&mut editor, Action::Notice(PromptNotice::Clear, tx));
            apply(&mut editor, Action::Gone(id));
            assert!(editor.draft.0.is_empty());
            assert!(matches!(rx.try_recv(), Ok(Outbound::Closing(_))));
            assert!(matches!(
                rx.try_recv(),
                Ok(Outbound::Reply(Request {
                    cmd: Command::ClosePrompt,
                    ..
                }))
            ));
        }
    }

    #[tokio::test]
    async fn missing_done_closes_socket_without_sending_even_on_late_done() {
        use futures::StreamExt;
        let (client, server) = UnixStream::pair().unwrap();
        let (mut out, mut notices) = futures::channel::mpsc::channel(4);
        let task = tokio::spawn(async move { session(client, &mut out).await });
        let (r, mut w) = server.into_split();
        let mut lines = BufReader::new(r).lines();
        let first: Request =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(matches!(first.cmd, Command::WatchPrompt));
        let mut bytes = serde_json::to_vec(&PromptNotice::Show {
            id: 1,
            target: None,
            retry: None,
        })
        .unwrap();
        bytes.push(b'\n');
        w.write_all(&bytes).await.unwrap();
        let Message::Typing(show) = notices.next().await.unwrap() else {
            panic!()
        };
        let mut editor = Editor::default();
        apply(&mut editor, show);
        let id = editor.surface().unwrap();
        type_in(&mut editor, id, "Do not send");
        apply(&mut editor, Action::Close(id, Exit::Send));
        assert!(
            tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        task.await.unwrap().unwrap();
        apply(&mut editor, Action::Disconnected);
        apply(&mut editor, Action::Gone(id));
        assert!(editor.draft.0.is_empty() && editor.surface().is_none());
    }
}
