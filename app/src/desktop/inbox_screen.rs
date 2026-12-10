//! Settings for the Inbox checks that run with job scans.

use iced::widget::{button, column, row, text, text_input};
use iced::{Element, Fill, Task};

use super::{GAP, Runner, style, widgets};
use crate::dashboard::Health;
use crate::job_scan::inbox::{self, Account, Source};

pub(super) struct State {
    host: String,
    port: String,
    username: String,
    password: String,
    connected: Option<Source>,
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
            connected: None,
            busy: false,
            said: None,
        }
    }
}

#[derive(Clone)]
pub enum Msg {
    Load,
    Loaded(Result<Option<Source>, String>),
    Host(String),
    Port(String),
    Username(String),
    Password(String),
    Connect,
    UseTideMail,
    Disconnect,
    Changed(Result<Option<Source>, String>),
}

pub(super) fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load if !state.busy => {
            state.busy = true;
            return runner.run(
                |context| async move { inbox::source(context.db()).await },
                |result| Msg::Loaded(result.and_then(|source| source.map_err(|e| e.to_string()))),
            );
        }
        Msg::Loaded(result) => {
            state.busy = false;
            match result {
                Ok(source) => {
                    if let Some(Source::Imap(account)) = &source {
                        state.host = account.host.clone();
                        state.port = account.port.to_string();
                        state.username = account.username.clone();
                    }
                    state.connected = source;
                }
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
                |result| Msg::Changed(result.and_then(|saved| saved.map(|account| Some(Source::Imap(account))))),
            );
        }
        Msg::UseTideMail if !state.busy => {
            state.password.clear();
            state.said = None;
            state.busy = true;
            return runner.run(
                |context| async move { inbox::connect_tidemail(&context).await },
                |result| Msg::Changed(result.and_then(|saved| saved.map(|()| Some(Source::TideMail)))),
            );
        }
        Msg::Disconnect if !state.busy => {
            state.password.clear();
            state.said = None;
            state.busy = true;
            return runner.run(
                |context| async move { inbox::disconnect(&context).await },
                |result| Msg::Changed(result.and_then(|saved| saved.map(|()| None))),
            );
        }
        Msg::Changed(result) => {
            state.busy = false;
            state.said = Some(result.map(|connected| {
                let message = source_message(connected.as_ref());
                state.connected = connected;
                message
            }));
        }
        _ => {}
    }
    Task::none()
}

pub(super) fn view(state: &State) -> Element<'_, Msg> {
    let can_connect =
        !state.busy && !state.host.trim().is_empty() && !state.username.trim().is_empty() && !state.password.is_empty();
    let using_tidemail = matches!(state.connected, Some(Source::TideMail));
    let mut page = column![
        text("Application inbox").font(style::title_font()).size(style::TITLE_SIZE),
        text("Job scans look for application confirmations in your Inbox and add them to Applied, not on Jobnet yet.")
            .size(style::BODY_SIZE),
        widgets::card(
            column![
                widgets::section_title("TideMail"),
                text("Use the Inbox already synced by TideMail on this computer.")
                    .style(style::secondary)
                    .size(style::BODY_SIZE),
                button(if using_tidemail { "Using TideMail" } else { "Use TideMail" })
                    .style(style::primary_button)
                    .on_press_maybe((!state.busy && !using_tidemail).then_some(Msg::UseTideMail)),
            ].spacing(8).into(),
        ),
        widgets::card(
            column![
                widgets::section_title("Direct IMAP"),
                text("Use your provider's IMAP app password. For Gmail, use your full email address with imap.gmail.com and port 993.")
                    .style(style::secondary)
                    .size(style::BODY_SIZE),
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
                    button(if matches!(state.connected, Some(Source::Imap(_))) { "Update connection" } else { "Connect IMAP" })
                        .style(style::primary_button)
                        .on_press_maybe(can_connect.then_some(Msg::Connect)),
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
    } else if state.connected.is_some() {
        page = page.push(widgets::message_bar(
            Health::Ready,
            source_message(state.connected.as_ref()),
        ));
    }
    if state.connected.is_some() {
        page = page.push(
            button("Disconnect Inbox")
                .style(style::row_button)
                .on_press_maybe((!state.busy).then_some(Msg::Disconnect)),
        );
    }
    page.into()
}

fn source_message(source: Option<&Source>) -> &'static str {
    match source {
        Some(Source::TideMail) => "Using the TideMail Inbox cache.",
        Some(Source::Imap(_)) => "Inbox connected over IMAP.",
        None => "Inbox disconnected.",
    }
}
