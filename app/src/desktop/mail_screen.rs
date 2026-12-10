//! The Email settings screen: pick a mail driver (Auto, TideMail, or default mailto app),
//! configure driver options and scan match digests, and check the inbox for company replies or
//! job alerts.

use std::sync::Arc;

use iced::widget::{Column, button, checkbox, column, container, row, text, text_input};
use iced::{Center, Element, Fill, Task};

use super::style;
use super::widgets::{self, CARD_PADDING, ROW_PADDING};
use super::{GAP, Runner};
use crate::dashboard::Health;
use crate::mail::drivers::tidemail;
use crate::mail::replies::{self, ReplySyncReport};
use crate::mail::service::{self, DigestResult, InboxPreset, InboxSearchResult, MailOverview};
use crate::mail::{AUTO_DRIVER, MailConfig, MailMessageDetail};

#[derive(Default)]
pub struct State {
    overview: Option<Result<MailOverview, String>>,
    draft_driver: String,
    tidemail_executable: String,
    tidemail_account: String,
    digest_enabled: bool,
    digest_to: String,
    digest_min_score: String,
    digest_include_closed: bool,
    inbox_query: String,
    inbox_result: Option<Result<InboxSearchResult, String>>,
    selected_message: Option<Result<MailMessageDetail, String>>,
    digest_preview: Option<String>,
    busy: bool,
    inbox_busy: bool,
    said: Option<(Health, String)>,
}

#[derive(Debug, Clone)]
pub enum Msg {
    Load,
    Loaded(Arc<Result<MailOverview, String>>),
    PickDriver(String),
    TideMailExecutable(String),
    TideMailAccount(String),
    DigestEnabled(bool),
    DigestTo(String),
    DigestMinScore(String),
    DigestIncludeClosed(bool),
    Save,
    Saved(Arc<Result<MailOverview, String>>),
    PreviewDigest,
    SendTestDigest,
    DigestDone {
        dry_run: bool,
        answer: Arc<Result<DigestResult, String>>,
    },
    InboxQueryChanged(String),
    SearchReplies,
    SyncReplies,
    RepliesSynced(Arc<Result<ReplySyncReport, String>>),
    SearchAlerts,
    SearchCustom,
    InboxLoaded(Arc<Result<InboxSearchResult, String>>),
    ReadMessage(String),
    MessageLoaded(Arc<Result<MailMessageDetail, String>>),
    CloseMessage,
}

impl State {
    fn sync_from_overview(&mut self, overview: &MailOverview) {
        self.draft_driver = overview.config.driver.clone();
        self.tidemail_executable = overview.config.driver_option_str(tidemail::ID, "executable");
        self.tidemail_account = overview.config.driver_option_str(tidemail::ID, "account");
        self.digest_enabled = overview.config.digest_enabled;
        self.digest_to = overview.config.digest_to.clone();
        self.digest_min_score = overview.config.digest_min_score.to_string();
        self.digest_include_closed = overview.config.digest_include_closed;
    }

    fn build_config(&self) -> Result<MailConfig, String> {
        let mut cfg = self
            .overview
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .map(|ov| ov.config.clone())
            .unwrap_or_default();
        cfg.driver = if self.draft_driver.trim().is_empty() {
            AUTO_DRIVER.to_string()
        } else {
            self.draft_driver.trim().to_string()
        };
        cfg.set_driver_option(tidemail::ID, "executable", &self.tidemail_executable);
        cfg.set_driver_option(tidemail::ID, "account", &self.tidemail_account);
        cfg.digest_enabled = self.digest_enabled;
        cfg.digest_to = self.digest_to.trim().to_string();
        cfg.digest_min_score = self
            .digest_min_score
            .trim()
            .parse::<i64>()
            .map_err(|_| "Enter a whole number between 0 and 100 for the minimum score.".to_string())?;
        cfg.digest_include_closed = self.digest_include_closed;
        cfg.validate().map_err(|e| e.message)?;
        Ok(cfg)
    }
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load => {
            state.busy = true;
            return runner.run(
                |context| async move { service::overview(&context).await.map_err(|e| e.message) },
                |read| Msg::Loaded(Arc::new(read.and_then(|res| res))),
            );
        }
        Msg::Loaded(result) => {
            state.busy = false;
            if let Ok(ov) = result.as_ref() {
                state.sync_from_overview(ov);
            }
            state.overview = Some((*result).clone());
        }
        Msg::PickDriver(driver) => state.draft_driver = driver,
        Msg::TideMailExecutable(path) => state.tidemail_executable = path,
        Msg::TideMailAccount(account) => state.tidemail_account = account,
        Msg::DigestEnabled(enabled) => state.digest_enabled = enabled,
        Msg::DigestTo(to) => state.digest_to = to,
        Msg::DigestMinScore(score) => state.digest_min_score = score,
        Msg::DigestIncludeClosed(include) => state.digest_include_closed = include,
        Msg::Save => {
            let cfg = match state.build_config() {
                Ok(cfg) => cfg,
                Err(why) => {
                    state.said = Some((Health::Attention, why));
                    return Task::none();
                }
            };
            state.busy = true;
            state.said = None;
            return runner.run(
                move |context| async move { service::save_config(&context, cfg).await.map_err(|e| e.message) },
                |saved| Msg::Saved(Arc::new(saved.and_then(|res| res))),
            );
        }
        Msg::Saved(result) => {
            state.busy = false;
            match result.as_ref() {
                Ok(ov) => {
                    state.sync_from_overview(ov);
                    state.overview = Some(Ok(ov.clone()));
                    let health = if ov.status.available {
                        Health::Ready
                    } else {
                        Health::Attention
                    };
                    state.said = Some((health, format!("Saved. {}", ov.status.summary)));
                }
                Err(why) => {
                    state.said = Some((Health::Attention, why.clone()));
                }
            }
        }
        Msg::PreviewDigest => {
            return run_digest(state, true, runner);
        }
        Msg::SendTestDigest => {
            return run_digest(state, false, runner);
        }
        Msg::DigestDone { dry_run, answer } => {
            state.busy = false;
            match answer.as_ref() {
                Ok(result) => {
                    state.digest_preview = Some(format!(
                        "To: {}\nSubject: {}\n\n{}",
                        result.recipient, result.subject, result.body
                    ));
                    let summary = if dry_run {
                        format!(
                            "Preview ready ({} match{} for {}).",
                            result.match_count,
                            if result.match_count == 1 { "" } else { "es" },
                            result.recipient
                        )
                    } else {
                        result.outcome.summary.clone()
                    };
                    state.said = Some((Health::Ready, summary));
                }
                Err(why) => {
                    state.said = Some((Health::Attention, why.clone()));
                }
            }
        }
        Msg::InboxQueryChanged(query) => state.inbox_query = query,
        Msg::SearchReplies => return run_inbox(state, InboxPreset::CompanyReplies, runner),
        Msg::SyncReplies => {
            state.inbox_busy = true;
            state.said = None;
            return runner.run(
                |context| async move { replies::sync_replies(&context).await.map_err(|e| e.message) },
                |res| Msg::RepliesSynced(Arc::new(res.and_then(|res| res))),
            );
        }
        Msg::RepliesSynced(result) => {
            state.inbox_busy = false;
            match result.as_ref() {
                Ok(report) => {
                    let msg = if report.updates.is_empty() {
                        report.summary()
                    } else {
                        format!("{} (Reported in notifications.)", report.summary())
                    };
                    state.said = Some((Health::Ready, msg));
                }
                Err(why) => {
                    state.said = Some((Health::Attention, why.clone()));
                }
            }
        }
        Msg::SearchAlerts => return run_inbox(state, InboxPreset::JobAlerts, runner),
        Msg::SearchCustom => {
            let query = state.inbox_query.clone();
            return run_inbox(state, InboxPreset::Custom(query), runner);
        }
        Msg::InboxLoaded(result) => {
            state.inbox_busy = false;
            state.selected_message = None;
            state.inbox_result = Some((*result).clone());
        }
        Msg::ReadMessage(id) => {
            state.inbox_busy = true;
            return runner.run(
                move |context| async move { service::read_message(&context, &id).await.map_err(|e| e.message) },
                |read| Msg::MessageLoaded(Arc::new(read.and_then(|res| res))),
            );
        }
        Msg::MessageLoaded(result) => {
            state.inbox_busy = false;
            state.selected_message = Some((*result).clone());
        }
        Msg::CloseMessage => state.selected_message = None,
    }
    Task::none()
}

fn run_digest(state: &mut State, dry_run: bool, runner: &Runner) -> Task<Msg> {
    let cfg = match state.build_config() {
        Ok(cfg) => cfg,
        Err(why) => {
            state.said = Some((Health::Attention, why));
            return Task::none();
        }
    };
    state.busy = true;
    state.said = None;
    runner.run(
        move |context| async move {
            service::save_config(&context, cfg).await.map_err(|e| e.message)?;
            service::send_manual_digest(&context, dry_run)
                .await
                .map_err(|e| e.message)
        },
        move |res| Msg::DigestDone {
            dry_run,
            answer: Arc::new(res.and_then(|res| res)),
        },
    )
}

fn run_inbox(state: &mut State, preset: InboxPreset, runner: &Runner) -> Task<Msg> {
    state.inbox_busy = true;
    state.said = None;
    runner.run(
        move |context| async move { service::search_inbox(&context, preset).await.map_err(|e| e.message) },
        |res| Msg::InboxLoaded(Arc::new(res.and_then(|res| res))),
    )
}

pub fn view(state: &State) -> Element<'_, Msg> {
    let mut body = Column::new().spacing(GAP * 1.25).push(
        column![
            text("Email").font(style::title_font()).size(style::TITLE_SIZE),
            widgets::caption(
                "Driver-based email integration: TideMail for drafts with PDFs, inbox search, and scan digests, or your OS default email app."
            ),
        ]
        .spacing(4),
    );

    if let Some((health, message)) = &state.said {
        body = body.push(widgets::message_bar(*health, message.as_str()));
    }

    match &state.overview {
        None => {
            body = body.push(widgets::caption("Checking email driver…"));
        }
        Some(Err(why)) => {
            body = body.push(widgets::message_bar(Health::Attention, why.as_str()));
        }
        Some(Ok(overview)) => {
            body = body.push(driver_card(state, overview));
            body = body.push(digest_card(state, overview));
            body = body.push(inbox_card(state, overview));
        }
    }

    body.into()
}

fn driver_card<'a>(state: &'a State, overview: &'a MailOverview) -> Element<'a, Msg> {
    let mut choices = row![
        button(text("Auto").size(style::BODY_SIZE))
            .style(style::subtle_button(state.draft_driver == AUTO_DRIVER))
            .on_press_maybe((!state.busy).then_some(Msg::PickDriver(AUTO_DRIVER.to_string()))),
    ]
    .spacing(8);

    for desc in &overview.available_drivers {
        let selected = state.draft_driver == desc.id;
        choices = choices.push(
            button(text(desc.label.as_str()).size(style::BODY_SIZE))
                .style(style::subtle_button(selected))
                .on_press_maybe((!state.busy).then_some(Msg::PickDriver(desc.id.clone()))),
        );
    }

    let status_health = if overview.status.available {
        Health::Ready
    } else {
        Health::Attention
    };
    let caps = overview.status.capabilities.summary_labels().join(" · ");

    let mut content = Column::new()
        .spacing(GAP)
        .push(widgets::section_title("Mail driver"))
        .push(choices)
        .push(widgets::message_bar(status_health, overview.status.summary.as_str()));

    if !caps.is_empty() {
        content = content.push(widgets::caption(format!(
            "Active driver: {} · Supports: {caps}",
            overview.status.driver_label
        )));
    }

    let show_tidemail_opts = state.draft_driver == tidemail::ID
        || (state.draft_driver == AUTO_DRIVER && overview.resolved_driver == tidemail::ID);
    if show_tidemail_opts {
        if !overview.status.accounts.is_empty() {
            let mut accounts_row = row![
                button(text("Default account").size(style::BODY_SIZE))
                    .style(style::subtle_button(state.tidemail_account.is_empty()))
                    .on_press_maybe((!state.busy).then_some(Msg::TideMailAccount(String::new()))),
            ]
            .spacing(8);
            for account in &overview.status.accounts {
                let selected = state.tidemail_account == account.id || state.tidemail_account == account.name;
                accounts_row = accounts_row.push(
                    button(text(account.display_label()).size(style::BODY_SIZE))
                        .style(style::subtle_button(selected))
                        .on_press_maybe((!state.busy).then_some(Msg::TideMailAccount(account.id.clone()))),
                );
            }
            content = content.push(
                column![
                    text("TideMail account")
                        .font(style::semibold())
                        .size(style::CAPTION_SIZE),
                    accounts_row,
                ]
                .spacing(6),
            );
        }

        content = content.push(
            column![
                text("TideMail executable (optional)")
                    .font(style::semibold())
                    .size(style::CAPTION_SIZE),
                text_input(
                    "Auto-detected from PATH or ~/.local/bin/tidemail",
                    &state.tidemail_executable
                )
                .on_input(Msg::TideMailExecutable)
                .size(style::BODY_SIZE)
                .padding(8)
                .style(style::text_field),
            ]
            .spacing(6),
        );
    }

    let actions = row![
        button(text(if state.busy { "Saving…" } else { "Save settings" }).size(style::BODY_SIZE))
            .style(style::primary_button)
            .on_press_maybe((!state.busy).then_some(Msg::Save)),
        button(text("Check driver").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.busy).then_some(Msg::Load)),
    ]
    .spacing(8);
    content = content.push(actions);

    widgets::card(container(content).padding(CARD_PADDING).into())
}

fn digest_card<'a>(state: &'a State, overview: &'a MailOverview) -> Element<'a, Msg> {
    let can_send = overview.status.capabilities.send && overview.status.available;
    let mut content = Column::new()
        .spacing(GAP)
        .push(widgets::section_title("Match digests"))
        .push(widgets::caption(
            "Email yourself a concise summary when a job scan finds matches worth a look.",
        ))
        .push(
            checkbox(state.digest_enabled)
                .label("Email a digest after scans find good matches")
                .on_toggle(Msg::DigestEnabled)
                .size(16)
                .text_size(style::BODY_SIZE)
                .style(style::check_box),
        )
        .push(
            row![
                column![
                    text("Send digests to")
                        .font(style::semibold())
                        .size(style::CAPTION_SIZE),
                    text_input("Blank uses your TideMail account's email", &state.digest_to)
                        .on_input(Msg::DigestTo)
                        .size(style::BODY_SIZE)
                        .padding(8)
                        .style(style::text_field),
                ]
                .spacing(6)
                .width(Fill),
                column![
                    text("Minimum score (%)")
                        .font(style::semibold())
                        .size(style::CAPTION_SIZE),
                    text_input("70", &state.digest_min_score)
                        .on_input(Msg::DigestMinScore)
                        .size(style::BODY_SIZE)
                        .padding(8)
                        .style(style::text_field),
                ]
                .spacing(6)
                .width(140),
            ]
            .spacing(GAP),
        )
        .push(
            checkbox(state.digest_include_closed)
                .label("Also mention saved jobs that closed")
                .on_toggle(Msg::DigestIncludeClosed)
                .size(16)
                .text_size(style::BODY_SIZE)
                .style(style::check_box),
        );

    if !can_send {
        content = content.push(widgets::caption(
            "The active driver can't send digests automatically. Switch to TideMail to enable match digests.",
        ));
    }

    let actions = row![
        button(text("Save settings").size(style::BODY_SIZE))
            .style(style::primary_button)
            .on_press_maybe((!state.busy).then_some(Msg::Save)),
        button(text("Preview digest").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.busy && can_send).then_some(Msg::PreviewDigest)),
        button(text("Send test digest").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.busy && can_send).then_some(Msg::SendTestDigest)),
    ]
    .spacing(8);
    content = content.push(actions);

    if let Some(preview) = &state.digest_preview {
        content = content
            .push(widgets::divider())
            .push(text("Last digest").font(style::semibold()).size(style::CAPTION_SIZE))
            .push(
                container(text(preview.as_str()).size(style::CAPTION_SIZE))
                    .padding(ROW_PADDING)
                    .width(Fill)
                    .style(style::card),
            );
    }

    widgets::card(container(content).padding(CARD_PADDING).into())
}

fn inbox_card<'a>(state: &'a State, overview: &'a MailOverview) -> Element<'a, Msg> {
    let can_read = overview.status.capabilities.read_inbox && overview.status.available;
    let mut content = Column::new()
        .spacing(GAP)
        .push(widgets::section_title("Inbox check"))
        .push(widgets::caption(
            "Search your cached inbox for replies from applied or followed companies, or job alerts from Jobindex, Jobnet, LinkedIn, and Indeed.",
        ));

    if !can_read {
        content = content.push(widgets::caption(
            "Inbox search requires a driver with inbox access (such as TideMail).",
        ));
        return widgets::card(container(content).padding(CARD_PADDING).into());
    }

    let quick = row![
        button(text("Company replies").size(style::BODY_SIZE))
            .style(style::primary_button)
            .on_press_maybe((!state.inbox_busy).then_some(Msg::SearchReplies)),
        button(text("Sync reply statuses").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.inbox_busy).then_some(Msg::SyncReplies)),
        button(text("Job alerts").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.inbox_busy).then_some(Msg::SearchAlerts)),
    ]
    .spacing(8);

    let search_bar = row![
        text_input("Search sender, company, or subject…", &state.inbox_query)
            .on_input(Msg::InboxQueryChanged)
            .on_submit(Msg::SearchCustom)
            .size(style::BODY_SIZE)
            .padding(8)
            .style(style::text_field)
            .width(Fill),
        button(text(if state.inbox_busy { "Searching…" } else { "Search" }).size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.inbox_busy).then_some(Msg::SearchCustom)),
    ]
    .spacing(8)
    .align_y(Center);

    content = content.push(quick).push(search_bar);

    if let Some(result) = &state.inbox_result {
        match result {
            Err(why) => {
                content = content.push(widgets::message_bar(Health::Attention, why.as_str()));
            }
            Ok(found) => {
                content = content.push(widgets::caption(found.note.as_str()));
                if found.messages.is_empty() {
                    content = content.push(widgets::caption("No matching messages found in the cached inbox."));
                } else {
                    let mut list = Column::new().spacing(6);
                    for msg in &found.messages {
                        let unread_prefix = if msg.read { "" } else { "● " };
                        let subject = if msg.subject.trim().is_empty() {
                            "(No subject)"
                        } else {
                            msg.subject.as_str()
                        };
                        let mut meta = format!("{} · {}", msg.from, short_date(&msg.date));
                        if let Some(tag) = &msg.matched_tag {
                            meta = format!("[{tag}] {meta}");
                        }
                        let row_item = container(
                            row![
                                column![
                                    text(format!("{unread_prefix}{subject}"))
                                        .font(style::semibold())
                                        .size(style::BODY_SIZE),
                                    widgets::caption(meta),
                                ]
                                .spacing(2)
                                .width(Fill),
                                button(text("Read").size(style::CAPTION_SIZE))
                                    .style(style::standard_button)
                                    .on_press_maybe((!state.inbox_busy).then_some(Msg::ReadMessage(msg.id.clone()))),
                            ]
                            .spacing(12)
                            .align_y(Center),
                        )
                        .padding(ROW_PADDING)
                        .width(Fill)
                        .style(style::card);
                        list = list.push(row_item);
                    }
                    content = content.push(list);
                }
            }
        }
    }

    if let Some(detail) = &state.selected_message {
        content = content.push(widgets::divider());
        match detail {
            Err(why) => {
                content = content.push(widgets::message_bar(Health::Attention, why.as_str()));
            }
            Ok(msg) => {
                let header = row![
                    column![
                        text(msg.summary.subject.as_str())
                            .font(style::semibold())
                            .size(style::SECTION_SIZE),
                        widgets::caption(format!(
                            "From: {} · {}",
                            msg.summary.from,
                            short_date(&msg.summary.date)
                        )),
                    ]
                    .spacing(2)
                    .width(Fill),
                    button(text("Close").size(style::CAPTION_SIZE))
                        .style(style::standard_button)
                        .on_press(Msg::CloseMessage),
                ]
                .spacing(12)
                .align_y(Center);
                let body_text = if msg.text_body.trim().is_empty() {
                    "(No plain-text body cached for this message.)"
                } else {
                    msg.text_body.as_str()
                };
                content = content.push(header).push(
                    container(text(body_text).size(style::BODY_SIZE))
                        .padding(CARD_PADDING)
                        .width(Fill)
                        .style(style::card),
                );
            }
        }
    }

    widgets::card(container(content).padding(CARD_PADDING).into())
}

fn short_date(raw: &str) -> String {
    raw.split('T').next().unwrap_or(raw).trim().to_string()
}
