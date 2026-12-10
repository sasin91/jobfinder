//! Settings for the Inbox checks that run with job scans.

use iced::widget::{button, column, row, text, text_input};
use iced::{Element, Fill, Task};

use super::{GAP, Runner, style, widgets};
use crate::dashboard::Health;
use crate::job_scan::inbox::{self, Account};

pub(super) struct State {
    host: String,
    port: String,
    username: String,
    password: String,
    connected: bool,
    busy: bool,
    said: Option<Result<&'static str, String>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            host: "imap.gmail.com".into(),
            port: "993".into(),
            username: String::new(),
            password: String::new(),
            connected: false,
            busy: false,
            said: None,
        }
    }
}

#[derive(Clone)]
pub enum Msg {
    Load,
    Loaded(Result<Option<Account>, String>),
    Host(String),
    Port(String),
    Username(String),
    Password(String),
    Connect,
    Disconnect,
    Changed(Result<bool, String>),
}

pub(super) fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load if !state.busy => {
            state.busy = true;
            return runner.run(
                |context| async move { inbox::account(context.db()).await },
                |result| Msg::Loaded(result.and_then(|account| account.map_err(|e| e.to_string()))),
            );
        }
        Msg::Loaded(result) => {
            state.busy = false;
            match result {
                Ok(Some(account)) => {
                    state.host = account.host;
                    state.port = account.port.to_string();
                    state.username = account.username;
                    state.connected = true;
                }
                Ok(None) => state.connected = false,
                Err(why) => state.said = Some(Err(why)),
            }
        }
        Msg::Host(host) => state.host = host,
        Msg::Port(port) => state.port = port,
        Msg::Username(username) => state.username = username,
        Msg::Password(password) => state.password = password,
        Msg::Connect if !state.busy => {
            let Ok(port) = state.port.trim().parse() else {
                state.said = Some(Err("Enter a TLS port number (usually 993).".into()));
                return Task::none();
            };
            let account = Account {
                host: state.host.clone(),
                port,
                username: state.username.clone(),
            };
            let password = std::mem::take(&mut state.password);
            state.said = None;
            state.busy = true;
            return runner.run(
                move |context| async move { inbox::connect(&context, account, password).await },
                |result| Msg::Changed(result.and_then(|saved| saved.map(|()| true))),
            );
        }
        Msg::Disconnect if !state.busy => {
            state.password.clear();
            state.said = None;
            state.busy = true;
            return runner.run(
                |context| async move { inbox::disconnect(&context).await },
                |result| Msg::Changed(result.and_then(|saved| saved.map(|()| false))),
            );
        }
        Msg::Changed(result) => {
            state.busy = false;
            state.said = Some(result.map(|connected| {
                state.connected = connected;
                if connected {
                    "Inbox connected."
                } else {
                    "Inbox disconnected."
                }
            }));
        }
        _ => {}
    }
    Task::none()
}

pub(super) fn view(state: &State) -> Element<'_, Msg> {
    let can_connect =
        !state.busy && !state.host.trim().is_empty() && !state.username.trim().is_empty() && !state.password.is_empty();
    let mut page = column![
        text("Application inbox").font(style::title_font()).size(style::TITLE_SIZE),
        text("Job scans look for application confirmations in your Inbox and add them to Applied, not on Jobnet yet.")
            .size(style::BODY_SIZE),
        text("Use your provider's IMAP app password. For Gmail, use your full email address with imap.gmail.com and port 993.")
            .style(style::secondary)
            .size(style::BODY_SIZE),
        widgets::card(
            column![
                row![
                    column![
                        text("IMAP server"),
                        text_input("imap.gmail.com", &state.host).on_input_maybe((!state.busy).then_some(Msg::Host)),
                    ].spacing(4).width(Fill),
                    column![
                        text("TLS port"),
                        text_input("993", &state.port).on_input_maybe((!state.busy).then_some(Msg::Port)),
                    ].spacing(4).width(100),
                ].spacing(GAP),
                text("Email address or IMAP username"),
                text_input("you@example.com", &state.username)
                    .on_input_maybe((!state.busy).then_some(Msg::Username)),
                text("App password"),
                text_input("", &state.password)
                    .secure(true)
                    .on_input_maybe((!state.busy).then_some(Msg::Password)),
                row![
                    button(if state.connected { "Update connection" } else { "Connect Inbox" })
                        .style(style::primary_button)
                        .on_press_maybe(can_connect.then_some(Msg::Connect)),
                    button("Disconnect Inbox")
                        .style(style::row_button)
                        .on_press_maybe((state.connected && !state.busy).then_some(Msg::Disconnect)),
                ].spacing(GAP),
            ].spacing(8).into(),
        ),
    ].spacing(GAP);
    if state.busy {
        page = page.push(text("Working with Inbox settings…").style(style::secondary));
    } else if let Some(said) = &state.said {
        page = page.push(match said {
            Ok(text) => widgets::message_bar(Health::Ready, *text),
            Err(text) => widgets::message_bar(Health::Attention, text.as_str()),
        });
    } else if state.connected {
        page = page.push(widgets::message_bar(Health::Ready, "Inbox connected."));
    }
    page.into()
}
