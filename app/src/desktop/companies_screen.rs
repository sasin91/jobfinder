//! The Companies screen: the companies followed for openings (companies), each a card with its
//! links, its last check, its follow-up day and its override score, and the form that adds or
//! edits one, all through company_service. A company with neither a career page nor a LinkedIn
//! page is a lead.

use iced::widget::{Column, button, column, container, pick_list, row, text, text_editor, text_input};
use iced::{Center, Element, Fill, Task};

use super::style;
use super::widgets::{self, CARD_PADDING, ROW_PADDING};
use super::{GAP, Runner};
use crate::companies::company_card::{self, CompanyCard};
use crate::companies::company_model::STATUSES;
use crate::companies::company_service::{self, CompanyForm, MAX_NOTES, OVERRIDE_TAGS, SaveError};
use crate::dashboard::Health;
use crate::job_scan::job_search_rules::{MAX_FIELD, MAX_NAME, MAX_URL};
use crate::job_scan::search_service::{self, SearchName};

/// A form field's width.
const FIELD_WIDTH: f32 = 460.0;
/// The follow-up day's field width.
const DAY_WIDTH: f32 = 160.0;
/// The notes box's height.
const NOTES_HEIGHT: f32 = 110.0;
/// The length of a yyyy-mm-dd day.
const DAY_LENGTH: usize = 10;

/// Which of the screen's pages shows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Page {
    #[default]
    List,
    /// The form for a company, 0 for a new one.
    Form(i64),
}

/// A choice of a pick list: what it shows and what it stands for.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice<T> {
    label: String,
    value: T,
}

impl<T> std::fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Default)]
pub struct State {
    page: Page,
    /// None until read; Err says why they couldn't be.
    cards: Option<Result<Vec<CompanyCard>, String>>,
    form: FormState,
    busy: bool,
    confirm_delete: bool,
    said: Option<(Health, String)>,
}

/// The form as it is being filled.
#[derive(Default)]
struct FormState {
    /// Read; false while the company is read.
    ready: bool,
    form: CompanyForm,
    notes: text_editor::Content,
    searches: Vec<SearchName>,
    errors: Vec<String>,
}

impl State {
    pub fn page(&self) -> Page {
        self.page
    }

    /// Back to the list, as a visit from the sidebar starts.
    pub fn show_list(&mut self) {
        self.page = Page::List;
        self.said = None;
    }
}

#[derive(Debug, Clone)]
pub enum Msg {
    Load,
    Loaded(Result<Vec<CompanyCard>, String>),
    Go(Page),
    FormRead(Result<Box<(CompanyForm, Vec<SearchName>)>, String>),
    Name(String),
    PageUrl(String),
    LinkedinUrl(String),
    Address(String),
    Contact(String),
    Notes(text_editor::Action),
    Status(Choice<&'static str>),
    FollowUpOn(String),
    Override(Choice<Option<&'static str>>),
    Search(Choice<Option<i64>>),
    Save,
    Saved(Result<String, Vec<String>>),
    AskDelete,
    CancelDelete,
    Delete(i64),
    Deleted(Result<String, String>),
    /// A link to open in the browser.
    OpenWeb(String),
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load => return load(state, runner),
        Msg::Loaded(cards) => state.cards = Some(cards),
        Msg::Go(page) => {
            state.page = page;
            state.confirm_delete = false;
            state.said = None;
            return load(state, runner);
        }
        Msg::FormRead(Ok(read)) => {
            let (form, searches) = *read;
            state.form = FormState {
                ready: true,
                notes: text_editor::Content::with_text(&form.notes),
                form,
                searches,
                errors: Vec::new(),
            };
        }
        Msg::FormRead(Err(why)) => {
            state.page = Page::List;
            state.said = Some((Health::Attention, why));
            return load(state, runner);
        }
        Msg::Name(typed) => state.form.form.name = typed,
        Msg::PageUrl(typed) => state.form.form.page_url = typed,
        Msg::LinkedinUrl(typed) => state.form.form.linkedin_url = typed,
        Msg::Address(typed) => state.form.form.address = typed,
        Msg::Contact(typed) => state.form.form.contact = typed,
        Msg::Notes(action) => state.form.notes.perform(action),
        Msg::Status(choice) => state.form.form.status = choice.value.to_string(),
        Msg::FollowUpOn(typed) => state.form.form.follow_up_on = typed,
        Msg::Override(choice) => state.form.form.override_score = choice.value.unwrap_or("").to_string(),
        Msg::Search(choice) => state.form.form.job_search_id = choice.value,
        Msg::Save => {
            let Page::Form(id) = state.page else {
                return Task::none();
            };
            state.busy = true;
            let mut form = state.form.form.clone();
            form.notes = state.form.notes.text();
            return runner.run(
                move |context| async move {
                    match company_service::save(&context, id, &form).await {
                        Ok((_, said)) => Ok(said),
                        Err(SaveError::Invalid(errors)) => Err(errors),
                        Err(SaveError::Failed(e)) => Err(vec![e.message]),
                    }
                },
                |saved| Msg::Saved(saved.unwrap_or_else(|why| Err(vec![why]))),
            );
        }
        Msg::Saved(Ok(said)) => {
            state.busy = false;
            state.page = Page::List;
            state.said = Some((Health::Ready, said));
            return load(state, runner);
        }
        Msg::Saved(Err(errors)) => {
            state.busy = false;
            state.form.errors = errors;
        }
        Msg::AskDelete => state.confirm_delete = true,
        Msg::CancelDelete => state.confirm_delete = false,
        Msg::Delete(id) => {
            state.busy = true;
            return runner.run(
                move |context| async move {
                    company_service::delete(&context, id)
                        .await
                        .map(str::to_string)
                        .map_err(|e| e.message)
                },
                |deleted| Msg::Deleted(deleted.and_then(|deleted| deleted)),
            );
        }
        Msg::Deleted(deleted) => {
            state.busy = false;
            state.confirm_delete = false;
            state.page = Page::List;
            state.said = Some(match deleted {
                Ok(said) => (Health::Ready, said),
                Err(why) => (Health::Attention, why),
            });
            return load(state, runner);
        }
        // Opened by the window.
        Msg::OpenWeb(_) => {}
    }
    Task::none()
}

/// Reads what the page shown needs: the cards, or the form and the searches it can pick.
fn load(state: &mut State, runner: &Runner) -> Task<Msg> {
    match state.page {
        Page::List => runner.run(
            |context| async move { company_service::cards(&context).await.map_err(|e| e.message) },
            |cards| Msg::Loaded(cards.and_then(|cards| cards)),
        ),
        Page::Form(id) => {
            state.form = FormState::default();
            runner.run(
                move |context| async move {
                    let form = company_service::form(&context, id).await.map_err(|e| e.message)?;
                    let searches = search_service::search_names(&context).await.map_err(|e| e.message)?;
                    Ok(Box::new((form, searches)))
                },
                |read| Msg::FormRead(read.and_then(|read| read)),
            )
        }
    }
}

pub fn view(state: &State) -> Element<'_, Msg> {
    match state.page {
        Page::List => list_view(state),
        Page::Form(id) => form_view(state, id),
    }
}

/// What the last click came to, under the title.
fn said_bar(state: &State) -> Option<Element<'_, Msg>> {
    state
        .said
        .as_ref()
        .map(|(health, said)| widgets::message_bar(*health, said.as_str()))
}

fn list_view(state: &State) -> Element<'_, Msg> {
    let title = widgets::page_title(
        "Companies",
        widgets::note(
            "Companies you want to work for. The job scan checks their career page and LinkedIn page once a day and matches every opening it finds. A company with no website yet is a lead: keep who to talk to and when to follow up.",
        ),
    );
    let add = button(text("Add a company").size(style::BODY_SIZE))
        .padding([8.0, 16.0])
        .style(style::primary_button)
        .on_press(Msg::Go(Page::Form(0)));
    let mut screen = Column::new()
        .spacing(GAP * 1.5)
        .push(row![container(title).width(Fill), add].align_y(Center).spacing(GAP));
    screen = screen.extend(said_bar(state));
    let body: Element<'_, Msg> = match &state.cards {
        None => widgets::note("Reading the companies…"),
        Some(Err(why)) => widgets::message_bar(Health::Attention, why.as_str()),
        Some(Ok(cards)) if cards.is_empty() => widgets::card(
            column![
                widgets::section_title("No companies yet"),
                widgets::note(
                    "Add a company whose openings you want to see first, like a local firm with a career page, or a café that just opened.",
                ),
            ]
            .spacing(8)
            .padding(CARD_PADDING)
            .into(),
        ),
        Some(Ok(cards)) => widgets::card(widgets::rows(cards.iter().map(card_row))),
    };
    screen.push(body).into()
}

/// One company in the list.
fn card_row(card: &CompanyCard) -> Element<'_, Msg> {
    let chip = container(text(card.chip).size(style::CAPTION_SIZE))
        .padding([2.0, 8.0])
        .style(style::chip(card.chip_health));
    let heading = row![
        text(card.name.as_str()).font(style::semibold()).size(style::BODY_SIZE),
        chip
    ]
    .spacing(8)
    .align_y(Center);
    let mut about = Column::new().spacing(4).push(heading);
    if !card.links.is_empty() {
        about = about.push(
            row(card.links.iter().map(|(label, link)| {
                button(text(*label).size(style::CAPTION_SIZE))
                    .padding(0)
                    .style(style::link_button)
                    .on_press(Msg::OpenWeb(link.clone()))
                    .into()
            }))
            .spacing(12),
        );
    }
    about = about.push(widgets::caption(card.checked.as_str()));
    if let Some(error) = &card.error {
        about = about.push(widgets::errors_line(error.as_str()));
    }
    for line in [&card.about, &card.note, &card.override_line].into_iter().flatten() {
        about = about.push(widgets::caption(line.as_str()));
    }
    if let Some((follow_up, due)) = &card.follow_up {
        let health = if *due { Health::Attention } else { Health::Neutral };
        about = about.push(
            text(follow_up.as_str())
                .size(style::CAPTION_SIZE)
                .style(style::health_text(health)),
        );
    }
    row![
        container(about).width(Fill),
        button(text("Edit").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press(Msg::Go(Page::Form(card.id))),
    ]
    .spacing(14)
    .align_y(Center)
    .padding(ROW_PADDING)
    .into()
}

fn form_view(state: &State, id: i64) -> Element<'_, Msg> {
    let title = if id == 0 { "Add a company" } else { "Edit company" };
    let mut screen = Column::new().spacing(GAP * 1.5).push(widgets::page_title(
        title,
        widgets::note("Where its openings show, how following it stands, and how its matches count."),
    ));
    screen = screen.extend(said_bar(state));
    let filled = &state.form;
    if !filled.ready {
        return screen.push(widgets::note("Reading the company…")).into();
    }
    let form = &filled.form;
    let fields = Column::new()
        .spacing(14)
        .padding(CARD_PADDING)
        .push(widgets::field("Name", input("Cafeteket", &form.name, MAX_NAME, Msg::Name), None))
        .push(widgets::field(
            "Career page (optional)",
            input("https://ephort.dk/karriere", &form.page_url, MAX_URL, Msg::PageUrl),
            Some("Read once a day. Only when its text has changed is the model asked which openings it lists."),
        ))
        .push(widgets::field(
            "LinkedIn company page (optional)",
            input(
                "https://www.linkedin.com/company/ephort/",
                &form.linkedin_url,
                MAX_URL,
                Msg::LinkedinUrl,
            ),
            Some("Its Jobs tab and its posts saying it is hiring, read in JobFinder's signed-in browser (Job searches signs it in)."),
        ))
        .push(widgets::field(
            "Where it is (optional)",
            input("Vestergade 4, Odense", &form.address, MAX_FIELD, Msg::Address),
            None,
        ))
        .push(widgets::field(
            "Who to talk to (optional)",
            input("Mette, the owner · 12 34 56 78", &form.contact, MAX_FIELD, Msg::Contact),
            None,
        ))
        .push(widgets::field(
            "Notes (optional)",
            text_editor(&filled.notes)
                .placeholder("Opened in November. Ask about weekend shifts.")
                .on_action(Msg::Notes)
                .size(style::BODY_SIZE)
                .padding(8)
                .height(NOTES_HEIGHT)
                .style(style::text_area)
                .width(FIELD_WIDTH)
                .into(),
            Some(notes_note()),
        ))
        .push(widgets::field("How it stands", status_pick(form), None))
        .push(widgets::field(
            "Follow up on (optional)",
            text_input("2026-12-01", &form.follow_up_on)
                .on_input(|typed| Msg::FollowUpOn(typed.chars().take(DAY_LENGTH).collect()))
                .size(style::BODY_SIZE)
                .padding(8)
                .style(style::text_field)
                .width(DAY_WIDTH)
                .into(),
            Some("yyyy-mm-dd. You get a notification that day."),
        ))
        .push(widgets::field(
            "Score its matches as",
            override_pick(form),
            Some("Wherever its posts are found. The match keeps its real percent; Top and Good also get a résumé and application written right away."),
        ))
        .push(widgets::field(
            "Add its openings to",
            search_pick(form, &filled.searches),
            None,
        ))
        .extend((!filled.errors.is_empty()).then(|| widgets::errors(&filled.errors)))
        .push(
            button(text("Save company").size(style::BODY_SIZE))
                .padding([8.0, 16.0])
                .style(style::primary_button)
                .on_press_maybe((!state.busy).then_some(Msg::Save)),
        );
    screen = screen.push(widgets::card(fields.into()));
    if id != 0 {
        screen = screen.push(widgets::section("Stop following it", delete_card(state, id)));
    }
    screen.into()
}

/// The notes box's note: how long it may be.
fn notes_note() -> &'static str {
    static NOTE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("Up to {MAX_NOTES} characters. The first line shows in the list."));
    NOTE.as_str()
}

/// A one-line text box of at most max characters.
fn input<'a>(placeholder: &'a str, value: &'a str, max: usize, on_input: fn(String) -> Msg) -> Element<'a, Msg> {
    text_input(placeholder, value)
        .on_input(move |typed| on_input(typed.chars().take(max).collect()))
        .size(style::BODY_SIZE)
        .padding(8)
        .style(style::text_field)
        .width(FIELD_WIDTH)
        .into()
}

/// A pick list of choices with selected picked, as the form's are drawn.
fn pick<'a, T: Clone + PartialEq + 'a>(
    choices: Vec<Choice<T>>,
    selected: Option<Choice<T>>,
    on_pick: fn(Choice<T>) -> Msg,
) -> Element<'a, Msg> {
    pick_list(choices, selected, on_pick)
        .text_size(style::BODY_SIZE)
        .padding(8)
        .style(style::pick_field)
        .menu_style(style::pick_menu)
        .width(FIELD_WIDTH)
        .into()
}

fn status_pick(form: &CompanyForm) -> Element<'_, Msg> {
    let choices: Vec<Choice<&'static str>> = STATUSES
        .into_iter()
        .map(|status| Choice {
            label: company_card::status_label(status).to_string(),
            value: status,
        })
        .collect();
    let selected = choices.iter().find(|choice| choice.value == form.status).cloned();
    pick(choices, selected, Msg::Status)
}

fn override_pick(form: &CompanyForm) -> Element<'_, Msg> {
    let choices: Vec<Choice<Option<&'static str>>> = std::iter::once(None)
        .chain(OVERRIDE_TAGS.into_iter().map(Some))
        .map(|tag| Choice {
            label: match tag {
                None => "Its real score (no override)".to_string(),
                Some(tag) => company_card::override_label(Some(tag)),
            },
            value: tag,
        })
        .collect();
    let picked = (!form.override_score.is_empty()).then_some(form.override_score.as_str());
    let selected = choices.iter().find(|choice| choice.value == picked).cloned();
    pick(choices, selected, Msg::Override)
}

fn search_pick<'a>(form: &CompanyForm, searches: &[SearchName]) -> Element<'a, Msg> {
    let choices: Vec<Choice<Option<i64>>> = std::iter::once(Choice {
        label: "Your newest active job search".to_string(),
        value: None,
    })
    .chain(searches.iter().map(|search| Choice {
        label: search.name.clone(),
        value: Some(search.id),
    }))
    .collect();
    let selected = choices
        .iter()
        .find(|choice| choice.value == form.job_search_id)
        .cloned();
    pick(choices, selected, Msg::Search)
}

fn delete_card(state: &State, id: i64) -> Element<'_, Msg> {
    let buttons = if state.confirm_delete {
        row![
            button(text("Cancel").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press(Msg::CancelDelete),
            button(text("Stop following").size(style::BODY_SIZE))
                .style(style::danger_button)
                .on_press_maybe((!state.busy).then_some(Msg::Delete(id))),
        ]
    } else {
        row![
            button(text("Stop following").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press(Msg::AskDelete)
        ]
    };
    row![
        text("Its notes go. Matches found there stay in your match lists.")
            .size(style::CAPTION_SIZE)
            .style(style::secondary)
            .width(Fill),
        buttons.spacing(8),
    ]
    .spacing(14)
    .align_y(Center)
    .padding(ROW_PADDING)
    .into()
}
