//! The Settings screen: the settings pages, each opening its screen, scan writing preferences,
//! and where the app's data is.

use iced::widget::{Column, button, column, container, row, space, text, text_input};
use iced::{Center, Element, Fill, Task};

use super::{GAP, Message, Runner, Screen, style, updates, widgets};
use crate::context::Context;
use crate::dashboard::Health;
use crate::job_scan::scan_service;
use crate::preferences;

/// The padding inside a card.
const CARD_PADDING: f32 = 16.0;
const COUNT_WIDTH: f32 = 90.0;

#[derive(Default)]
pub struct State {
    auto_write_top: String,
    pdf_save_dir: String,
    pdf_status: Option<(Health, String)>,
    preferred_editor: String,
    editor_status: Option<(Health, String)>,
    loaded: bool,
    busy: bool,
    status: Option<(Health, String)>,
}

#[derive(Clone)]
pub enum Msg {
    Load,
    Loaded(Result<(i64, String, String), String>),
    EditAutoWriteTop(String),
    SaveAutoWriteTop,
    SavedAutoWriteTop(Result<i64, String>),
    EditPdfSaveDir(String),
    BrowsePdfSaveDir,
    PdfSaveDirPicked(Option<String>),
    SavePdfSaveDir,
    ResetPdfSaveDir,
    SavedPdfSaveDir(Result<String, String>),
    EditPreferredEditor(String),
    SavePreferredEditor,
    ResetPreferredEditor,
    SavedPreferredEditor(Result<String, String>),
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load => {
            state.busy = true;
            return runner.run(
                |context| async move {
                    let limit = scan_service::auto_write_top(context.db())
                        .await
                        .map_err(|e| e.to_string())?;
                    let pdf_dir = preferences::pdf_save_dir(context.db()).await.display().to_string();
                    let editor = preferences::preferred_editor(context.db()).await;
                    Ok((limit, pdf_dir, editor))
                },
                |answer| Msg::Loaded(answer.and_then(|r| r)),
            );
        }
        Msg::Loaded(result) => {
            state.busy = false;
            match result {
                Ok((limit, pdf_dir, editor)) => {
                    state.auto_write_top = limit.to_string();
                    state.pdf_save_dir = pdf_dir;
                    state.preferred_editor = editor;
                    state.loaded = true;
                }
                Err(why) => state.status = Some((Health::Attention, why)),
            }
        }
        Msg::EditAutoWriteTop(value) => {
            state.auto_write_top = value;
            state.status = None;
        }
        Msg::SaveAutoWriteTop if !state.busy => {
            let limit = match scan_service::parse_auto_write_top(&state.auto_write_top) {
                Ok(limit) => limit,
                Err(why) => {
                    state.status = Some((Health::Attention, why));
                    return Task::none();
                }
            };
            state.busy = true;
            state.status = None;
            return runner.run(
                move |context| async move {
                    scan_service::save_auto_write_top(context.db(), limit)
                        .await
                        .map(|()| limit)
                        .map_err(|e| e.message)
                },
                |answer| Msg::SavedAutoWriteTop(answer.and_then(|r| r)),
            );
        }
        Msg::SavedAutoWriteTop(result) => {
            state.busy = false;
            match result {
                Ok(limit) => {
                    state.auto_write_top = limit.to_string();
                    state.loaded = true;
                    let text = if limit == 0 {
                        "Saved. Automatic writing after scans is turned off.".to_string()
                    } else {
                        format!(
                            "Saved. Scans will write résumés and applications for the top {limit} qualifying match(es)."
                        )
                    };
                    state.status = Some((Health::Ready, text));
                }
                Err(why) => state.status = Some((Health::Attention, why)),
            }
        }
        Msg::EditPdfSaveDir(value) => {
            state.pdf_save_dir = value;
            state.pdf_status = None;
        }
        Msg::BrowsePdfSaveDir if !state.busy => {
            state.busy = true;
            state.pdf_status = None;
            let start = preferences::expand_tilde(&state.pdf_save_dir);
            return runner.run(
                move |_| async move {
                    let mut dialog = rfd::AsyncFileDialog::new().set_title("Choose default PDF save folder");
                    if start.is_dir() {
                        dialog = dialog.set_directory(&start);
                    }
                    dialog.pick_folder().await.map(|f| f.path().display().to_string())
                },
                |answer| Msg::PdfSaveDirPicked(answer.ok().flatten()),
            );
        }
        Msg::PdfSaveDirPicked(picked) => {
            state.busy = false;
            if let Some(folder) = picked {
                state.pdf_save_dir = folder;
                return update(state, Msg::SavePdfSaveDir, runner);
            }
        }
        Msg::SavePdfSaveDir if !state.busy => {
            let typed = state.pdf_save_dir.clone();
            if let Err(why) = preferences::parse_pdf_save_dir(&typed) {
                state.pdf_status = Some((Health::Attention, why));
                return Task::none();
            }
            state.busy = true;
            state.pdf_status = None;
            return runner.run(
                move |context| async move {
                    preferences::save_pdf_save_dir(context.db(), &typed)
                        .await
                        .map(|path| path.display().to_string())
                        .map_err(|e| e.message)
                },
                |answer| Msg::SavedPdfSaveDir(answer.and_then(|r| r)),
            );
        }
        Msg::ResetPdfSaveDir if !state.busy => {
            state.busy = true;
            state.pdf_status = None;
            return runner.run(
                |context| async move {
                    preferences::save_pdf_save_dir(context.db(), "")
                        .await
                        .map(|path| path.display().to_string())
                        .map_err(|e| e.message)
                },
                |answer| Msg::SavedPdfSaveDir(answer.and_then(|r| r)),
            );
        }
        Msg::SavedPdfSaveDir(result) => {
            state.busy = false;
            match result {
                Ok(path) => {
                    state.pdf_save_dir = path.clone();
                    state.loaded = true;
                    state.pdf_status = Some((Health::Ready, format!("Saved. PDFs default to {path}.")));
                }
                Err(why) => state.pdf_status = Some((Health::Attention, why)),
            }
        }
        Msg::EditPreferredEditor(value) => {
            state.preferred_editor = value;
            state.editor_status = None;
        }
        Msg::SavePreferredEditor if !state.busy => {
            let typed = state.preferred_editor.clone();
            if let Err(why) = preferences::parse_preferred_editor(&typed) {
                state.editor_status = Some((Health::Attention, why));
                return Task::none();
            }
            state.busy = true;
            state.editor_status = None;
            return runner.run(
                move |context| async move {
                    preferences::save_preferred_editor(context.db(), &typed)
                        .await
                        .map_err(|e| e.message)
                },
                |answer| Msg::SavedPreferredEditor(answer.and_then(|r| r)),
            );
        }
        Msg::ResetPreferredEditor if !state.busy => {
            state.busy = true;
            state.editor_status = None;
            return runner.run(
                |context| async move {
                    preferences::save_preferred_editor(context.db(), "")
                        .await
                        .map_err(|e| e.message)
                },
                |answer| Msg::SavedPreferredEditor(answer.and_then(|r| r)),
            );
        }
        Msg::SavedPreferredEditor(result) => {
            state.busy = false;
            match result {
                Ok(editor) => {
                    state.preferred_editor = editor.clone();
                    state.loaded = true;
                    state.editor_status = Some((Health::Ready, format!("Saved. External editor set to {editor}.")));
                }
                Err(why) => state.editor_status = Some((Health::Attention, why)),
            }
        }
        _ => {}
    }
    Task::none()
}

/// The settings pages: label, what it sets, and its screen.
const PAGES: [(&str, &str, Screen); 9] = [
    (
        "Email",
        "Mail driver (TideMail or default app), application drafts with PDFs, inbox check, and match digests.",
        Screen::Email,
    ),
    (
        "Writing",
        "Edit document prompts and teach Jobfinder your writing style.",
        Screen::Writing,
    ),
    (
        "Language models",
        "The API keys, and what each model is used for.",
        Screen::LanguageModels,
    ),
    (
        "Models",
        "Which models run each task, why, and Evaluate again.",
        Screen::LocalModel,
    ),
    (
        "Taxonomy",
        "The terms it learned from your matches: approve, reject or edit them.",
        Screen::Taxonomy,
    ),
    (
        "Job searches",
        "What the job scan searches for, and the posts it found.",
        Screen::JobSearches,
    ),
    (
        "Setup wizard",
        "Revisit guided setup for models, your CV, job sites and scanning.",
        Screen::Setup,
    ),
    ("Jobnet extension", "How to load it in Edge.", Screen::JoblogExtension),
    (
        "Devices",
        "Your phone or tablet: pair it, and see what is paired.",
        Screen::Devices,
    ),
];

pub fn view<'a>(context: &'a Context, state: &'a State, update: &'a updates::State) -> Element<'a, Message> {
    let mut pages = Column::new();
    for (index, (label, note, screen)) in PAGES.iter().enumerate() {
        if index > 0 {
            pages = pages.push(container(space()).width(Fill).height(1).style(style::divider));
        }
        pages = pages.push(page_row(label, note, *screen));
    }
    let mut scan_writing = column![
        text("Top matches to auto-write per scan")
            .font(style::semibold())
            .size(style::BODY_SIZE),
        row![
            text_input("3", &state.auto_write_top)
                .on_input(|v| Message::Settings(Msg::EditAutoWriteTop(v)))
                .on_submit(Message::Settings(Msg::SaveAutoWriteTop))
                .size(style::BODY_SIZE)
                .padding(8)
                .width(COUNT_WIDTH)
                .style(style::text_field),
            button(text("Save").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::SaveAutoWriteTop))),
        ]
        .spacing(10)
        .align_y(Center),
        text("After matching all posts in a scan, JobFinder writes tailored résumés and applications for up to this many top qualifying matches (default 3; 0 turns automatic writing off).")
            .size(style::CAPTION_SIZE)
            .style(style::secondary),
    ]
    .spacing(6)
    .padding([12.0, CARD_PADDING]);
    if let Some((health, message)) = &state.status {
        scan_writing = scan_writing.push(widgets::message_bar(*health, message.as_str()));
    }
    let default_pdf_hint = preferences::default_pdf_save_dir().display().to_string();
    let mut pdf_export = column![
        text("Default PDF save folder")
            .font(style::semibold())
            .size(style::BODY_SIZE),
        row![
            text_input(&default_pdf_hint, &state.pdf_save_dir)
                .on_input(|v| Message::Settings(Msg::EditPdfSaveDir(v)))
                .on_submit(Message::Settings(Msg::SavePdfSaveDir))
                .size(style::BODY_SIZE)
                .padding(8)
                .width(Fill)
                .style(style::text_field),
            button(text("Browse…").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::BrowsePdfSaveDir))),
            button(text("Save").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::SavePdfSaveDir))),
            button(text("Reset").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::ResetPdfSaveDir))),
        ]
        .spacing(8)
        .align_y(Center),
        text("Default folder offered when saving applications, résumés, CVs, or job ads as PDFs (default: ~/Documents).")
            .size(style::CAPTION_SIZE)
            .style(style::secondary),
    ]
    .spacing(6)
    .padding([12.0, CARD_PADDING]);
    if let Some((health, message)) = &state.pdf_status {
        pdf_export = pdf_export.push(widgets::message_bar(*health, message.as_str()));
    }
    let default_editor_hint = preferences::default_preferred_editor();
    let mut editor_card = column![
        text("Preferred editor")
            .font(style::semibold())
            .size(style::BODY_SIZE),
        row![
            text_input(&default_editor_hint, &state.preferred_editor)
                .on_input(|v| Message::Settings(Msg::EditPreferredEditor(v)))
                .on_submit(Message::Settings(Msg::SavePreferredEditor))
                .size(style::BODY_SIZE)
                .padding(8)
                .width(Fill)
                .style(style::text_field),
            button(text("Save").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::SavePreferredEditor))),
            button(text("Reset").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && state.loaded).then_some(Message::Settings(Msg::ResetPreferredEditor))),
        ]
        .spacing(8)
        .align_y(Center),
        text("Editor used when reviewing or polishing applications and résumés (e.g. nvim, hx, code --wait; defaults to $VISUAL / $EDITOR).")
            .size(style::CAPTION_SIZE)
            .style(style::secondary),
    ]
    .spacing(6)
    .padding([12.0, CARD_PADDING]);
    if let Some((health, message)) = &state.editor_status {
        editor_card = editor_card.push(widgets::message_bar(*health, message.as_str()));
    }
    let database = if context.database.path.is_empty() {
        "In memory".to_string()
    } else {
        context.database.path.clone()
    };
    let data = column![
        text("Database").font(style::semibold()).size(style::BODY_SIZE),
        text(database).size(style::CAPTION_SIZE).style(style::secondary),
    ]
    .spacing(2)
    .padding([12.0, CARD_PADDING]);
    column![
        column![
            text("Settings").font(style::title_font()).size(style::TITLE_SIZE),
            text("What the app runs on, and what it searches for.")
                .size(style::BODY_SIZE)
                .style(style::secondary),
        ]
        .spacing(4),
        updates::view(update).map(Message::Update),
        container(pages).width(Fill).style(style::card),
        text("Automatic writing").font(style::semibold()).size(style::SECTION_SIZE),
        container(scan_writing).width(Fill).style(style::card),
        text("PDF exports").font(style::semibold()).size(style::SECTION_SIZE),
        container(pdf_export).width(Fill).style(style::card),
        text("Document editor").font(style::semibold()).size(style::SECTION_SIZE),
        container(editor_card).width(Fill).style(style::card),
        text("Your data").font(style::semibold()).size(style::SECTION_SIZE),
        container(data).width(Fill).style(style::card),
    ]
    .spacing(GAP * 1.5)
    .into()
}

/// A settings page: its name and what it sets, opening its screen.
fn page_row(label: &'static str, note: &'static str, screen: Screen) -> Element<'static, Message> {
    button(
        row![
            column![
                text(label).font(style::semibold()).size(style::BODY_SIZE),
                text(note).size(style::CAPTION_SIZE).style(style::secondary),
            ]
            .spacing(2)
            .width(Fill),
            text("›").size(style::BODY_SIZE).style(style::secondary),
        ]
        .align_y(Center),
    )
    .padding([12.0, CARD_PADDING])
    .width(Fill)
    .style(style::row_button)
    .on_press(Message::Show(screen))
    .into()
}
