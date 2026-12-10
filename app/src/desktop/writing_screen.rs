use std::sync::Arc;

use iced::widget::{Column, button, column, row, text, text_editor};
use iced::{Element, Task};

use super::{GAP, Runner, style};
use crate::account::task_model;
use crate::llm_jobs::{self, ActiveGuard, JobKey, JobPayload};
use crate::matches::document_box::APPLICATION;
use crate::matches::document_writer::{WritingPreference, WritingPreferences};
use crate::matches::llm_key;
use crate::setup::setup_steps::learn_writing_style;

const FIELDS: [(WritingPreference, &str); 3] = [
    (WritingPreference::Application, "Application prompt"),
    (WritingPreference::Resume, "Résumé prompt"),
    (WritingPreference::Style, "Writing style"),
];

const SAMPLES: [&str; 4] = [
    "Paste your messages or transcript excerpts",
    "How would you describe a project you worked on to a colleague?",
    "What makes a job interesting enough for you to apply?",
    "Tell a colleague about something you improved and how you went about it.",
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Step {
    #[default]
    Start,
    Sample(usize),
    Model,
    Review,
    Done,
}

#[derive(Default)]
pub struct State {
    editors: [text_editor::Content; 3],
    samples: [text_editor::Content; 4],
    session: u64,
    busy: bool,
    saving: bool,
    loaded: bool,
    status: String,
    /// Who the samples go to, as the user reviewed it. Only the name is kept: a loaded local
    /// model holds a ticket that keeps other tasks from switching models until it is dropped.
    model: Option<String>,
    step: Step,
}

impl State {
    pub fn hide(&mut self) {
        if self.saving {
            self.samples = Default::default();
            self.model = None;
            self.step = Step::Start;
            return;
        }
        *self = Self {
            session: self.session + 1,
            ..Self::default()
        };
    }
}

#[derive(Clone)]
pub enum Msg {
    Load,
    OpenWizard,
    CloseWizard,
    GoToSample(usize),
    Start,
    ReviewModel,
    Edit(usize, text_editor::Action),
    Sample(usize, text_editor::Action),
    Save(usize, bool),
    Prepare,
    Learn,
    Loaded(u64, Result<[String; 3], String>),
    Saved(u64, usize, Result<String, String>),
    Prepared(u64, Result<String, String>),
    /// The style profile, or why not and, when the writing model changed since the user
    /// reviewed it, the model to review now.
    Learned(u64, Result<String, (String, Option<String>)>),
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    let session = state.session;
    match msg {
        Msg::Start if !state.busy => {
            state.step = Step::Start;
            state.status.clear();
        }
        Msg::GoToSample(index) if !state.busy => {
            state.step = Step::Sample(index);
            state.status.clear();
            state.model = None;
        }
        Msg::ReviewModel if !state.busy => {
            let count: usize = state
                .samples
                .iter()
                .map(|sample| sample.text().trim().chars().count())
                .sum();
            if count == 0 || count > 8000 {
                state.status = "Enter up to 8,000 characters of your own words.".into();
                return Task::none();
            }
            state.step = Step::Model;
            return update(state, Msg::Prepare, runner);
        }
        Msg::Load if !state.busy => {
            state.busy = true;
            return runner.run(
                |context| async move {
                    let app = WritingPreferences::load(context.db(), WritingPreference::Application).await?;
                    let resume = WritingPreferences::load(context.db(), WritingPreference::Resume).await?;
                    Ok::<_, sqlx::Error>([
                        app.prompt
                            .unwrap_or_else(|| WritingPreference::Application.default_text()),
                        resume
                            .prompt
                            .unwrap_or_else(|| WritingPreference::Resume.default_text()),
                        app.style.unwrap_or_default(),
                    ])
                },
                move |answer| Msg::Loaded(session, answer.and_then(|result| result.map_err(|e| e.to_string()))),
            );
        }
        Msg::Loaded(id, result) if id == session => {
            state.busy = false;
            match result {
                Ok(values) => {
                    state.editors = values.map(|value| text_editor::Content::with_text(&value));
                    state.loaded = true;
                }
                Err(error) => state.status = error,
            }
        }
        Msg::Edit(index, action) if !state.busy => state.editors[index].perform(action),
        Msg::Sample(index, action) if !state.busy => {
            state.samples[index].perform(action);
        }
        Msg::Save(index, reset) if state.loaded && !state.busy => {
            let (field, _) = FIELDS[index];
            let value = if reset {
                String::new()
            } else {
                state.editors[index].text().trim().to_owned()
            };
            if index < 2 && !reset && value.is_empty() {
                state.status = "Enter writing instructions or use Reset.".into();
                return Task::none();
            }
            if value.chars().count() > 8000 {
                state.status = "Keep the writing instructions under 8,000 characters.".into();
                return Task::none();
            }
            state.busy = true;
            state.saving = true;
            return runner.run(
                move |context| async move {
                    field.save(context.db(), &value).await?;
                    Ok::<_, sqlx::Error>(if reset { field.default_text() } else { value })
                },
                move |answer| {
                    Msg::Saved(
                        session,
                        index,
                        answer.and_then(|result| result.map_err(|e| e.to_string())),
                    )
                },
            );
        }
        Msg::Saved(id, index, result) if id == session => {
            state.busy = false;
            state.saving = false;
            match result {
                Ok(value) => {
                    state.editors[index] = text_editor::Content::with_text(&value);
                    state.status = "Saved.".into();
                    if state.step == Step::Review {
                        state.step = Step::Done;
                        state.samples = Default::default();
                    }
                }
                Err(error) => state.status = error,
            }
        }
        Msg::Prepare if state.loaded && !state.busy => {
            state.busy = true;
            state.status = "Loading the application-writing model…".into();
            return runner.run(
                // Loaded to start it and name it, then dropped while the user reviews.
                |context| async move {
                    llm_key::llm(&context, task_model::writing(APPLICATION))
                        .await
                        .map(|model| model.written_by)
                },
                move |answer| Msg::Prepared(session, answer.and_then(|result| result.map_err(|e| e.to_string()))),
            );
        }
        Msg::Prepared(id, result) if id == session => {
            state.busy = false;
            match result {
                Ok(model) => {
                    state.model = Some(model);
                    state.status.clear();
                }
                Err(error) => state.status = error,
            }
        }
        Msg::Learn if !state.busy => {
            let Some(reviewed) = state.model.clone() else {
                return Task::none();
            };
            let samples: Vec<String> = state
                .samples
                .iter()
                .map(|sample| sample.text().trim().to_owned())
                .filter(|sample| !sample.is_empty())
                .collect();
            if samples.is_empty() || samples.iter().map(|sample| sample.chars().count()).sum::<usize>() > 8000 {
                state.status = "Enter up to 8,000 characters of your own words.".into();
                return Task::none();
            }
            state.busy = true;
            state.status = "Learning your writing style…".into();
            runner.context.llm_jobs.begin(
                JobKey::LearnWritingStyle,
                "Learning writing style",
                "Analyzing your writing samples…",
                "writing",
            );
            return runner.run(
                move |context| async move {
                    let mut guard = ActiveGuard::new(Arc::clone(&context.llm_jobs), JobKey::LearnWritingStyle);
                    let res = async {
                        let model = llm_key::llm(&context, task_model::writing(APPLICATION))
                            .await
                            .map_err(|e| (e.to_string(), None))?;
                        if model.written_by != reviewed {
                            return Err((
                                format!(
                                    "The writing model is now {}. Review it before learning.",
                                    model.written_by
                                ),
                                Some(model.written_by),
                            ));
                        }
                        learn_writing_style(&model, samples).await.map_err(|why| (why, None))
                    }
                    .await;
                    guard.disarm();
                    match &res {
                        Ok(_) => {
                            let msg = "Your learned writing style is ready to review.";
                            context.llm_jobs.finish(
                                &JobKey::LearnWritingStyle,
                                true,
                                "Writing style learned".into(),
                                msg.into(),
                                "writing".into(),
                                JobPayload::None,
                            );
                            llm_jobs::notify(&context, true, "Writing style learned", msg, "writing").await;
                        }
                        Err((why, _)) => {
                            context.llm_jobs.finish(
                                &JobKey::LearnWritingStyle,
                                false,
                                "Writing style learning failed".into(),
                                why.clone(),
                                "writing".into(),
                                JobPayload::None,
                            );
                            llm_jobs::notify(&context, false, "Writing style learning failed", why, "writing").await;
                        }
                    }
                    res
                },
                move |answer| Msg::Learned(session, answer.map_err(|why| (why, None)).and_then(|result| result)),
            );
        }
        Msg::Learned(id, result) if id == session => {
            state.busy = false;
            match result {
                Ok(profile) => {
                    state.editors[2] = text_editor::Content::with_text(&profile);
                    state.step = Step::Review;
                    state.status = "Review the style profile and save it when it sounds like you.".into();
                }
                Err((error, changed)) => {
                    if changed.is_some() {
                        state.model = changed;
                    }
                    state.status = error;
                }
            }
        }
        _ => {}
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Msg> {
    let mut page = Column::new().spacing(GAP).push(text("Writing").size(style::TITLE_SIZE));
    if !state.status.is_empty() {
        page = page.push(text(&state.status));
    }
    if !state.loaded {
        return page
            .push(button("Load writing settings").on_press_maybe((!state.busy).then_some(Msg::Load)))
            .into();
    }
    for (index, (_, title)) in FIELDS.iter().enumerate() {
        page = page.push(
            column![
                text(*title).size(style::SECTION_SIZE),
                text_editor(&state.editors[index])
                    .height(160)
                    .padding(8)
                    .style(style::text_area)
                    .on_action(move |action| Msg::Edit(index, action)),
                row![
                    button("Save").on_press_maybe((!state.busy).then_some(Msg::Save(index, false))),
                    button(if index == 2 { "Clear" } else { "Reset" })
                        .on_press_maybe((!state.busy).then_some(Msg::Save(index, true))),
                ]
                .spacing(GAP),
            ]
            .spacing(8),
        );
    }
    page.push(button("Learn your writing style").on_press_maybe((!state.busy).then_some(Msg::OpenWizard)))
        .into()
}

pub fn wizard(state: &State) -> Element<'_, Msg> {
    let mut page = Column::new()
        .spacing(GAP)
        .push(text("Learn your writing style").size(style::TITLE_SIZE));
    if !state.loaded {
        return page
            .push(text(if state.status.is_empty() {
                "Loading writing settings…"
            } else {
                &state.status
            }))
            .push(button("Retry").on_press_maybe((!state.busy).then_some(Msg::Load)))
            .push(button("Back").on_press(Msg::CloseWizard))
            .into();
    }

    let content: Element<'_, Msg> = match state.step {
        Step::Start => column![
            text("A few examples help Jobfinder write applications and résumés in your voice."),
            text("Paste messages you wrote, answer three short questions, or do both. You’ll review the profile before saving it."),
            row![
                button("Paste examples").on_press(Msg::GoToSample(0)),
                button("Answer questions").on_press(Msg::GoToSample(1)),
            ].spacing(GAP),
        ].spacing(GAP).into(),
        Step::Sample(index) => {
            let mut controls = row![button("Back").on_press(if index == 0 { Msg::Start } else { Msg::GoToSample(index - 1) })]
                .spacing(GAP);
            if index < 3 {
                controls = controls.push(button(if index == 0 { "Answer questions" } else { "Next question" })
                    .on_press(Msg::GoToSample(index + 1)));
            }
            column![
                text(if index == 0 { "Writing examples".into() } else { format!("Question {index} of 3") })
                    .size(style::SECTION_SIZE),
                text(SAMPLES[index]),
                text_editor(&state.samples[index]).height(180).padding(8).style(style::text_area)
                    .placeholder(if index == 0 { "Use only words you wrote or spoke" } else { "Answer as you would in conversation" })
                    .on_action(move |action| Msg::Sample(index, action)),
                controls.push(button("Continue to model review").on_press(Msg::ReviewModel)),
            ].spacing(GAP).into()
        }
        Step::Model => {
            let action = if let Some(model) = &state.model {
                column![
                    text(format!("Learning will send these samples to {model}.")),
                    button("Learn my style").on_press_maybe((!state.busy).then_some(Msg::Learn)),
                ]
            } else {
                column![button("Load writing model").on_press_maybe((!state.busy).then_some(Msg::Prepare))]
            };
            column![
                text("Review the model").size(style::SECTION_SIZE),
                action.spacing(GAP),
                button("Edit examples").on_press_maybe((!state.busy).then_some(Msg::GoToSample(0))),
            ].spacing(GAP).into()
        }
        Step::Review => column![
            text("Review your style profile").size(style::SECTION_SIZE),
            text_editor(&state.editors[2]).height(180).padding(8).style(style::text_area)
                .on_action(|action| Msg::Edit(2, action)),
            row![
                button("Edit examples").on_press_maybe((!state.busy).then_some(Msg::GoToSample(0))),
                button("Save style").on_press_maybe((!state.busy && !state.editors[2].text().trim().is_empty())
                    .then_some(Msg::Save(2, false))),
            ].spacing(GAP),
        ].spacing(GAP).into(),
        Step::Done => column![text("Your writing style is saved. Future drafts and revisions will use it.")].into(),
    };
    if !state.status.is_empty() && state.step != Step::Done {
        page = page.push(text(&state.status));
    }
    page.push(content)
        .push(
            button(if state.step == Step::Done {
                "Done"
            } else {
                "Leave wizard"
            })
            .on_press_maybe((!state.saving).then_some(Msg::CloseWizard)),
        )
        .into()
}
