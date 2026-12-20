use std::sync::mpsc;

use eframe::egui;
use psst_backend::{
    login,
    lyrics::{self, LyricsSource, SourceChoice},
    playlist_order, search, settings, translate, updates,
};

use crate::{
    reorder::{self, Reorder},
    theme::{self, ThemeSource},
};

const DEEPL_URL: &str = "https://www.deepl.com/pro-api";
const LIBRETRANSLATE_URL: &str = "https://github.com/LibreTranslate/LibreTranslate";
const DASHBOARD_URL: &str = "https://developer.spotify.com/dashboard";
const UPSTREAM_URL: &str = "https://github.com/jpochyla/psst";

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Short hash of the commit built (`-modified` with local changes); empty when built
/// without git, e.g. from a release source archive.
const COMMIT: &str = git_version::git_version!(args = ["--always", "--exclude=*", "--dirty=-modified"], fallback = "");

/// "Check for updates", only when pressed.
enum UpdateCheck {
    Idle,
    Checking(mpsc::Receiver<Result<String, String>>),
    UpToDate,
    Newer(String),
    Failed(String),
}

/// Preferences stored in settings.json and edited here.
#[derive(Clone, Copy, PartialEq)]
pub struct Prefs {
    pub translate_auto: bool,
    pub translate_provider: translate::Provider,
    pub translate_fallback: bool,
    pub animations: bool,
    /// one of "auto", "en", "es"
    pub ui_language: &'static str,
    pub karaoke_words: bool,
    pub prefer_word_sync: bool,
    /// 0 = automatic
    pub lyrics_context: u8,
}

/// The lyrics sources, edited in the same section but not `Copy`.
#[derive(Clone, PartialEq)]
pub struct SourcePrefs {
    /// every source, in the user's order
    pub choices: Vec<SourceChoice>,
    /// another LyricsPlus instance
    pub lyricsplus_url: Option<String>,
}

impl SourcePrefs {
    pub fn for_search(&self) -> lyrics::Sources {
        lyrics::Sources {
            order: self.choices.iter().filter(|c| c.enabled).map(|c| c.source).collect(),
            lyricsplus_url: self.lyricsplus_url.clone(),
        }
    }
}

pub const MAX_LYRICS_CONTEXT: u8 = 5;

/// Normalizes a stored `ui_language` value to one of the selector options.
pub fn ui_language_option(value: &str) -> &'static str {
    settings::UI_LANGUAGES.into_iter().find(|code| *code == value).unwrap_or("auto")
}

/// Grip, number, name and switch of a lyrics source. The response is the one of the row,
/// without the switch.
fn source_row(ui: &mut egui::Ui, number: usize, choice: &mut SourceChoice) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 34.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let response = ui.interact(rect, ui.id().with(("lyrics_source", choice.source)), egui::Sense::click());
    let fill = if response.hovered() { ui.visuals().widgets.hovered.weak_bg_fill } else { theme::card_fill() };
    ui.painter().rect_filled(rect, theme::rounding(), fill);
    let weak = ui.visuals().weak_text_color();
    for dy in [-4.0, 0.0, 4.0] {
        let y = rect.center().y + dy;
        ui.painter().hline(rect.left() + 12.0..=rect.left() + 24.0, y, egui::Stroke::new(1.5_f32, weak));
    }
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(12.0, 0.0)).with_min_x(rect.left() + 36.0))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    // labels that can't be selected leave the press to the row
    row.add(egui::Label::new(egui::RichText::new(number.to_string()).weak()).selectable(false));
    let name = egui::RichText::new(choice.source.label());
    row.add(egui::Label::new(if choice.enabled { name } else { name.weak() }).selectable(false));
    row.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        switch(ui, &mut choice.enabled, choice.source.label());
    });
    response.on_hover_cursor(egui::CursorIcon::Grab)
}

fn switch(ui: &mut egui::Ui, on: &mut bool, label: &str) {
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(34.0, 18.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, *on, label));
    // instant in Fast mode, where `animation_time` is 0
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let visuals = ui.style().interact(&response);
    let off = ui.visuals().widgets.inactive.bg_fill.lerp_to_gamma(ui.visuals().weak_text_color(), 0.35);
    let radius = rect.height() / 2.0;
    ui.painter().rect(rect, radius, off.lerp_to_gamma(theme::accent_color(), t), visuals.bg_stroke);
    let x = egui::lerp(rect.left() + radius..=rect.right() - radius, t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), radius - 3.0, ui.visuals().panel_fill);
}

/// Status line at the bottom of the window, translated when drawn.
enum Status {
    SearchConnected,
    SearchConnectFailed(String),
    DeeplKeySaved,
    LibreSaved,
    CompleteLoginInBrowser,
    UserNamesCleared,
    VersionInfoCopied,
}

impl Status {
    fn text(&self) -> String {
        match self {
            Status::SearchConnected => t!("settings.search_connected_msg").to_string(),
            Status::SearchConnectFailed(e) => t!("settings.search_connect_failed", error = e).to_string(),
            Status::DeeplKeySaved => t!("settings.deepl_key_saved_msg").to_string(),
            Status::LibreSaved => t!("settings.libre_saved_msg").to_string(),
            Status::CompleteLoginInBrowser => t!("login.complete_in_browser").to_string(),
            Status::UserNamesCleared => t!("settings.user_names_cleared").to_string(),
            Status::VersionInfoCopied => t!("about.copied").to_string(),
        }
    }
}

#[derive(Default)]
pub struct Outcome {
    pub logged_out: bool,
    /// cambió la key de DeepL o la configuración de LibreTranslate
    pub deepl_changed: bool,
    pub new_prefs: Option<Prefs>,
    pub new_sources: Option<SourcePrefs>,
    pub user_names_cleared: bool,
    pub new_ui_scale: Option<f32>,
    pub new_theme_source: Option<ThemeSource>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Interface,
    Account,
    Lyrics,
    Search,
    Cache,
    About,
}

impl Section {
    const ALL: [Section; 6] =
        [Section::Interface, Section::Account, Section::Lyrics, Section::Search, Section::Cache, Section::About];

    fn title(self) -> std::borrow::Cow<'static, str> {
        match self {
            Section::Interface => t!("settings.interface"),
            Section::Account => t!("settings.account"),
            Section::Lyrics => t!("settings.translation"),
            Section::Search => t!("settings.search"),
            Section::Cache => t!("settings.cache"),
            Section::About => t!("about.title"),
        }
    }
}

pub struct SettingsUi {
    pub open: bool,
    section: Section,
    deepl_input: String,
    libre_url_input: String,
    libre_key_input: String,
    client_id_input: String,
    /// `None` until edited: shows the saved one
    lyricsplus_input: Option<String>,
    /// whether the last address entered was valid and saved, to say so next to it
    lyricsplus_saved: Option<bool>,
    sources_reorder: Reorder<LyricsSource>,
    status: Option<Status>,
    connecting: Option<mpsc::Receiver<Result<(), String>>>,
    /// la escala se aplica al soltar: cambiar el zoom en pleno arrastre hace saltar el slider.
    scale_input: f32,
    scale_dragging: bool,
    update_check: UpdateCheck,
}

impl SettingsUi {
    pub fn new() -> Self {
        Self {
            open: false,
            section: Section::Interface,
            deepl_input: String::new(),
            libre_url_input: translate::libretranslate_url().unwrap_or_default(),
            libre_key_input: String::new(),
            client_id_input: search::webapi_client_id().unwrap_or_default(),
            lyricsplus_input: None,
            lyricsplus_saved: None,
            sources_reorder: Reorder::default(),
            status: None,
            connecting: None,
            scale_input: settings::DEFAULT_UI_SCALE,
            scale_dragging: false,
            update_check: UpdateCheck::Idle,
        }
    }

    /// A row is being dragged: Esc puts it back instead of closing the page.
    pub fn dragging(&self) -> bool {
        self.sources_reorder.lifted().is_some()
    }

    /// Runs every frame, open or not: finishes a Web API login started from the page.
    pub fn poll(&mut self, ctx: &egui::Context) -> Outcome {
        let mut outcome = Outcome::default();
        if let Some(rx) = &self.connecting {
            match rx.try_recv() {
                Ok(result) => {
                    // `connect_webapi` ya limpió el cache de nombres.
                    outcome.user_names_cleared = result.is_ok();
                    self.status = Some(match result {
                        Ok(()) => Status::SearchConnected,
                        Err(e) => Status::SearchConnectFailed(e),
                    });
                    self.connecting = None;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(300)),
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        if let UpdateCheck::Checking(rx) = &self.update_check {
            match rx.try_recv() {
                Ok(Ok(tag)) if updates::is_newer(&tag, VERSION) => self.update_check = UpdateCheck::Newer(tag),
                Ok(Ok(_)) => self.update_check = UpdateCheck::UpToDate,
                Ok(Err(e)) => self.update_check = UpdateCheck::Failed(e),
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(300)),
                Err(mpsc::TryRecvError::Disconnected) => self.update_check = UpdateCheck::Idle,
            }
        }
        outcome
    }

    /// Full-page settings: section list on the left, the selected section on the right.
    pub fn page(&mut self, ui: &mut egui::Ui, ui_scale: f32, prefs: Prefs, sources: &SourcePrefs) -> Outcome {
        let mut outcome = Outcome::default();
        ui.horizontal(|ui| {
            if ui.button(t!("settings.back")).on_hover_text("Esc").clicked() {
                self.open = false;
            }
            ui.add_space(8.0);
            ui.heading(t!("settings.title"));
        });
        ui.add_space(8.0);

        egui::SidePanel::left("settings_sections")
            .resizable(false)
            .exact_width(200.0)
            .frame(egui::Frame::none())
            .show_inside(ui, |ui| {
                for section in Section::ALL {
                    let selected = self.section == section;
                    let label = egui::SelectableLabel::new(selected, section.title());
                    if ui.add_sized(egui::vec2(ui.available_width() - 12.0, 30.0), label).clicked() {
                        self.section = section;
                    }
                }
            });

        egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(16.0, 0.0))).show_inside(ui, |ui| {
            // moving a lifted row must not drag the page along
            egui::ScrollArea::vertical().auto_shrink(false).drag_to_scroll(!self.dragging()).show(ui, |ui| {
                ui.set_max_width(620.0);
                ui.heading(self.section.title());
                ui.add_space(8.0);
                match self.section {
                    Section::Interface => self.interface_section(ui, ui_scale, prefs, &mut outcome),
                    Section::Account => {
                        ui.label(egui::RichText::new(t!("settings.logged_in")).weak());
                        if ui.button(t!("settings.log_out")).on_hover_text(t!("settings.log_out_tooltip")).clicked() {
                            login::logout();
                            outcome.logged_out = true;
                        }
                    }
                    Section::Lyrics => self.lyrics_section(ui, prefs, sources, &mut outcome),
                    Section::Search => self.search_section(ui, &mut outcome),
                    Section::About => self.about_section(ui, ui_scale),
                    Section::Cache => {
                        if ui
                            .button(t!("settings.clear_user_names"))
                            .on_hover_text(t!("settings.clear_user_names_tooltip"))
                            .clicked()
                        {
                            search::clear_user_name_cache();
                            outcome.user_names_cleared = true;
                            self.status = Some(Status::UserNamesCleared);
                        }
                    }
                }
                if let Some(status) = &self.status {
                    ui.add_space(14.0);
                    ui.label(status.text());
                }
            });
        });
        outcome
    }

    fn interface_section(&mut self, ui: &mut egui::Ui, ui_scale: f32, prefs: Prefs, outcome: &mut Outcome) {
        if !self.scale_dragging {
            self.scale_input = ui_scale;
        }
        ui.horizontal(|ui| {
            ui.label(t!("settings.scale"));
            let slider = ui
                .add(
                    egui::Slider::new(&mut self.scale_input, settings::MIN_UI_SCALE..=settings::MAX_UI_SCALE)
                        .step_by(settings::UI_SCALE_STEP as f64)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                        .custom_parser(|s| s.trim().trim_end_matches('%').trim().parse::<f64>().ok().map(|p| p / 100.0)),
                )
                .on_hover_text("Ctrl + \"+\" / Ctrl + \"-\" / Ctrl + 0");
            self.scale_dragging = slider.dragged();
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                outcome.new_ui_scale = Some(self.scale_input);
            }
            if ui.button(t!("settings.reset")).clicked() {
                outcome.new_ui_scale = Some(settings::DEFAULT_UI_SCALE);
            }
        });
        ui.horizontal(|ui| {
            ui.label(t!("settings.language"));
            // each language is listed by its own name, taken from its locale file
            let label = |code: &str| match code {
                "auto" => t!("settings.language_auto"),
                code => t!("language_name", locale = code),
            };
            let mut choice = prefs.ui_language;
            egui::ComboBox::from_id_salt("ui_language")
                .selected_text(label(choice))
                .show_ui(ui, |ui| {
                    for code in std::iter::once("auto").chain(settings::UI_LANGUAGES) {
                        ui.selectable_value(&mut choice, code, label(code));
                    }
                });
            if choice != prefs.ui_language {
                outcome.new_prefs = Some(Prefs { ui_language: choice, ..outcome.new_prefs.unwrap_or(prefs) });
            }
        });
        ui.horizontal(|ui| {
            ui.label(t!("settings.theme"));
            let current = theme::source();
            egui::ComboBox::from_id_salt("theme_source")
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    for source in ThemeSource::ALL {
                        if ui.selectable_label(source == current, source.label()).clicked() && source != current {
                            outcome.new_theme_source = Some(source);
                        }
                    }
                })
                .response
                .on_hover_text(t!("settings.theme_tooltip"));
        });
        ui.horizontal(|ui| {
            ui.label(t!("settings.mode"));
            let base = outcome.new_prefs.unwrap_or(prefs);
            let mut animations = base.animations;
            ui.selectable_value(&mut animations, false, t!("settings.mode_fast"))
                .on_hover_text(t!("settings.mode_fast_tooltip"));
            ui.selectable_value(&mut animations, true, t!("settings.mode_animated"))
                .on_hover_text(t!("settings.mode_animated_tooltip"));
            if animations != base.animations {
                outcome.new_prefs = Some(Prefs { animations, ..base });
            }
        });
        if let Some(msg) = theme::status() {
            ui.label(egui::RichText::new(msg).small().color(ui.visuals().warn_fg_color));
        }
    }

    fn lyrics_section(&mut self, ui: &mut egui::Ui, prefs: Prefs, sources: &SourcePrefs, outcome: &mut Outcome) {
        let mut new_prefs = outcome.new_prefs.unwrap_or(prefs);
        ui.checkbox(&mut new_prefs.karaoke_words, t!("settings.karaoke_words"))
            .on_hover_text(t!("settings.karaoke_words_tooltip"));
        ui.checkbox(&mut new_prefs.prefer_word_sync, t!("settings.prefer_word_sync"))
            .on_hover_text(t!("settings.prefer_word_sync_tooltip"));
        ui.horizontal(|ui| {
            ui.label(t!("settings.lyrics_context"));
            let label = |lines: u8| if lines == 0 { t!("settings.lyrics_context_auto").to_string() } else { lines.to_string() };
            egui::ComboBox::from_id_salt("lyrics_context")
                .selected_text(label(new_prefs.lyrics_context))
                .show_ui(ui, |ui| {
                    for lines in 0..=MAX_LYRICS_CONTEXT {
                        ui.selectable_value(&mut new_prefs.lyrics_context, lines, label(lines));
                    }
                })
                .response
                .on_hover_text(t!("settings.lyrics_context_tooltip"));
        });
        self.sources_list(ui, sources, outcome);

        ui.add_space(14.0);
        ui.label(egui::RichText::new(t!("settings.translation_heading")).size(16.0));
        ui.add_space(4.0);
        ui.checkbox(&mut new_prefs.translate_auto, t!("settings.translate_auto"))
            .on_hover_text(t!("settings.translate_auto_tooltip"));
        ui.horizontal(|ui| {
            ui.label(t!("settings.provider"));
            egui::ComboBox::from_id_salt("translate_provider")
                .selected_text(new_prefs.translate_provider.label())
                .show_ui(ui, |ui| {
                    for provider in translate::Provider::ALL {
                        ui.selectable_value(&mut new_prefs.translate_provider, provider, provider.label());
                    }
                });
        });
        ui.checkbox(&mut new_prefs.translate_fallback, t!("settings.translate_fallback"));
        if new_prefs != outcome.new_prefs.unwrap_or(prefs) {
            outcome.new_prefs = Some(new_prefs);
        }

        ui.add_space(10.0);
        ui.label(egui::RichText::new("DeepL").color(ui.visuals().text_color()));
        let has_key = translate::deepl_api_key().is_some();
        ui.label(
            egui::RichText::new(if has_key { t!("settings.deepl_key_saved") } else { t!("settings.deepl_no_key") })
                .weak(),
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.deepl_input)
                    .password(true)
                    .hint_text(t!("settings.deepl_key_hint"))
                    .desired_width(250.0),
            );
            if ui.add_enabled(!self.deepl_input.trim().is_empty(), egui::Button::new(t!("settings.save"))).clicked() {
                translate::set_deepl_api_key(&self.deepl_input);
                self.deepl_input.clear();
                self.status = Some(Status::DeeplKeySaved);
                outcome.deepl_changed = true;
            }
            if ui.add_enabled(has_key, egui::Button::new(t!("settings.delete"))).clicked() {
                translate::clear_deepl_api_key();
                outcome.deepl_changed = true;
            }
        });
        ui.hyperlink_to(t!("settings.deepl_get_key"), DEEPL_URL);

        ui.add_space(10.0);
        ui.label(egui::RichText::new("LibreTranslate").color(ui.visuals().text_color()));
        let libre_configured = translate::libretranslate_url().is_some();
        ui.label(
            egui::RichText::new(if libre_configured { t!("settings.libre_configured") } else { t!("settings.libre_not_configured") }).weak(),
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.libre_url_input)
                .hint_text(t!("settings.libre_url_hint"))
                .desired_width(330.0),
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.libre_key_input)
                    .password(true)
                    .hint_text(t!("settings.libre_key_hint"))
                    .desired_width(250.0),
            );
            if ui.add_enabled(!self.libre_url_input.trim().is_empty(), egui::Button::new(t!("settings.save"))).clicked() {
                translate::set_libretranslate(&self.libre_url_input, &self.libre_key_input);
                self.libre_key_input.clear();
                self.status = Some(Status::LibreSaved);
                outcome.deepl_changed = true;
            }
            if ui.add_enabled(libre_configured, egui::Button::new(t!("settings.delete"))).clicked() {
                translate::clear_libretranslate();
                self.libre_url_input.clear();
                outcome.deepl_changed = true;
            }
        });
        ui.hyperlink_to(t!("settings.libre_link"), LIBRETRANSLATE_URL);
    }

    /// Lyrics sources: a switch for each, moved by press and hold, and the LyricsPlus instance.
    fn sources_list(&mut self, ui: &mut egui::Ui, saved: &SourcePrefs, outcome: &mut Outcome) {
        let mut new = saved.clone();
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(t!("settings.lyrics_sources")).size(16.0));
            let default = lyrics::in_default_order(&new.choices);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(default != new.choices, egui::Button::new(t!("sidebar.reset_order"))).clicked() {
                    new.choices = default;
                }
            });
        });
        ui.label(egui::RichText::new(t!("settings.lyrics_sources_hint")).weak());
        ui.add_space(4.0);

        self.sources_reorder.begin(ui.ctx());
        let lifted = self.sources_reorder.lifted().copied();
        let (mut rows, mut pressed) = (Vec::new(), None);
        for (i, choice) in new.choices.iter_mut().enumerate() {
            let before = choice.enabled;
            let response = ui
                .scope(|ui| {
                    if lifted == Some(choice.source) {
                        // its place stays, faded, while the row itself follows the pointer
                        ui.set_opacity(0.35);
                    }
                    source_row(ui, i + 1, choice)
                })
                .inner;
            if !self.sources_reorder.clickable() {
                choice.enabled = before;
            }
            if Reorder::<LyricsSource>::pressed(ui, &response) {
                pressed = Some(choice.source);
            }
            rows.push((choice.source, response.rect));
        }
        let moved = self.sources_reorder.update(ui, &rows, pressed);
        if let Some((source, top_left, width)) = moved.lifted {
            if let Some(i) = new.choices.iter().position(|c| c.source == source) {
                reorder::floating(ui.ctx(), "lyrics_source_lifted", top_left, width, |ui| {
                    source_row(ui, i + 1, &mut new.choices[i].clone());
                });
            }
        }
        if let Some((source, slot)) = moved.dropped {
            if let Some(choice) = new.choices.iter().find(|c| c.source == source).copied() {
                playlist_order::move_to(&mut new.choices, &choice, slot);
            }
        }
        if new.choices.iter().all(|c| !c.enabled) {
            ui.label(egui::RichText::new(t!("settings.lyrics_sources_none")).color(ui.visuals().warn_fg_color));
        }
        ui.add_space(4.0);
        ui.label(egui::RichText::new(t!("settings.lyrics_privacy")).small().weak());

        ui.add_space(8.0);
        ui.label(t!("settings.lyricsplus_instance")).on_hover_text(t!("settings.lyricsplus_tooltip"));
        ui.horizontal(|ui| {
            let saved_url = saved.lyricsplus_url.clone().unwrap_or_default();
            let mut typed = self.lyricsplus_input.clone().unwrap_or_else(|| saved_url.clone());
            let field = egui::TextEdit::singleline(&mut typed).hint_text(lyrics::DEFAULT_LYRICSPLUS_URL).desired_width(330.0);
            let field = ui.add(field).on_hover_text(t!("settings.lyricsplus_tooltip"));
            if field.changed() {
                self.lyricsplus_input = Some(typed.clone());
                self.lyricsplus_saved = None;
            }
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let changed = typed.trim() != saved_url;
            if changed & (ui.add_enabled(changed, egui::Button::new(t!("settings.save"))).clicked() || enter) {
                let url = lyrics::parse_lyricsplus_url(&typed);
                self.lyricsplus_saved = Some(url.is_ok());
                if let Ok(url) = url {
                    new.lyricsplus_url = url;
                    self.lyricsplus_input = None;
                }
            }
            if ui.add_enabled(saved.lyricsplus_url.is_some(), egui::Button::new(t!("settings.lyricsplus_public"))).clicked() {
                new.lyricsplus_url = None;
                self.lyricsplus_input = None;
                self.lyricsplus_saved = Some(true);
            }
        });
        match self.lyricsplus_saved {
            Some(true) => drop(ui.label(egui::RichText::new(t!("settings.lyricsplus_saved")).weak())),
            Some(false) => drop(ui.label(egui::RichText::new(t!("settings.lyricsplus_bad_url")).color(ui.visuals().warn_fg_color))),
            None => {}
        }
        if new != *saved {
            outcome.new_sources = Some(new);
        }
    }

    fn about_section(&mut self, ui: &mut egui::Ui, ui_scale: f32) {
        // not `strong()`: the theme makes it invisible on a plain background
        ui.label(egui::RichText::new(format!("psst-egui {VERSION}")).size(18.0));
        if !COMMIT.is_empty() {
            ui.label(egui::RichText::new(t!("about.commit", commit = COMMIT)).weak());
        }
        ui.add_space(8.0);
        link(ui, &t!("about.repository"), updates::REPO_URL);
        link(ui, &t!("about.releases"), &format!("{}/releases", updates::REPO_URL));
        link(ui, &t!("about.report_issue"), &format!("{}/issues", updates::REPO_URL));
        ui.add_space(8.0);
        ui.label(t!("about.license"));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(t!("about.based_on"));
            link(ui, "psst", UPSTREAM_URL);
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui.button(t!("about.copy_info")).on_hover_text(t!("about.copy_info_tooltip")).clicked() {
                let info = version_info(ui_scale, ui.ctx().pixels_per_point());
                ui.output_mut(|o| o.copied_text = info);
                self.status = Some(Status::VersionInfoCopied);
            }
            let checking = matches!(self.update_check, UpdateCheck::Checking(_));
            if ui.add_enabled(!checking, egui::Button::new(t!("about.check_updates"))).clicked() {
                let (tx, rx) = mpsc::channel();
                let _ = std::thread::Builder::new().name("update-check".into()).spawn(move || {
                    let _ = tx.send(updates::latest_release());
                });
                self.update_check = UpdateCheck::Checking(rx);
            }
        });
        match &self.update_check {
            UpdateCheck::Idle => {}
            UpdateCheck::Checking(_) => {
                ui.label(egui::RichText::new(t!("about.checking")).weak());
            }
            UpdateCheck::UpToDate => {
                ui.label(t!("about.up_to_date", version = VERSION));
            }
            UpdateCheck::Newer(tag) => {
                ui.label(egui::RichText::new(t!("about.newer", version = tag)).color(ui.visuals().hyperlink_color));
                link(ui, &t!("about.download"), &format!("{}/releases/latest", updates::REPO_URL));
            }
            UpdateCheck::Failed(e) => {
                ui.label(egui::RichText::new(t!("about.check_failed", error = e)).color(ui.visuals().warn_fg_color));
            }
        }
    }

    fn search_section(&mut self, ui: &mut egui::Ui, outcome: &mut Outcome) {
        let configured = search::webapi_configured();
        ui.label(
            egui::RichText::new(if configured { t!("settings.search_connected") } else { t!("settings.search_not_connected") }).weak(),
        );
        if configured && !search::webapi_missing_edit_scopes().is_empty() {
            ui.label(egui::RichText::new(t!("settings.search_reconnect")).color(ui.visuals().warn_fg_color));
        }
        ui.add_space(6.0);
        ui.label(t!("settings.search_step1"));
        ui.horizontal(|ui| {
            ui.monospace(search::REDIRECT_URI);
            if ui.small_button(t!("settings.copy")).clicked() {
                ui.output_mut(|o| o.copied_text = search::REDIRECT_URI.to_string());
            }
        });
        ui.hyperlink_to(t!("settings.open_dashboard"), DASHBOARD_URL);
        ui.add_space(6.0);
        ui.label(t!("settings.search_step2"));
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.client_id_input)
                    .hint_text("Client ID")
                    .desired_width(250.0),
            );
            let can_connect = self.connecting.is_none() && !self.client_id_input.trim().is_empty();
            if ui.add_enabled(can_connect, egui::Button::new(t!("settings.connect"))).clicked() {
                search::set_webapi_client_id(&self.client_id_input);
                let (tx, rx) = mpsc::channel();
                let _ = std::thread::Builder::new().name("webapi-login".into()).spawn(move || {
                    let _ = tx.send(search::connect_webapi(|_| {}));
                });
                self.connecting = Some(rx);
                self.status = Some(Status::CompleteLoginInBrowser);
            }
            if ui.add_enabled(configured, egui::Button::new(t!("settings.disconnect"))).clicked() {
                search::disconnect_webapi();
                outcome.user_names_cleared = true;
            }
        });
    }
}

/// A link opened with the desktop's handler (`xdg-open`); the URL shows on hover.
fn link(ui: &mut egui::Ui, text: &str, url: &str) {
    let text = egui::RichText::new(text).color(ui.visuals().hyperlink_color);
    if ui.link(text).on_hover_text(url).clicked() {
        let _ = open::that_detached(url);
    }
}

/// The session: Wayland, X11 or XWayland (forced with `WINIT_UNIX_BACKEND=x11`), plus the desktop.
fn session_kind() -> String {
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty());
    let forced_x11 = std::env::var("WINIT_UNIX_BACKEND").is_ok_and(|v| v == "x11");
    let kind = match (set("WAYLAND_DISPLAY"), forced_x11, set("DISPLAY")) {
        (true, false, _) => "Wayland",
        (true, true, _) => "XWayland",
        (false, _, true) => "X11",
        _ => "unknown",
    };
    match std::env::var("XDG_CURRENT_DESKTOP") {
        Ok(desktop) if !desktop.is_empty() => format!("{kind} ({desktop})"),
        _ => kind.to_string(),
    }
}

/// For bug reports. Kept in English whatever the UI language, so any report reads the same.
fn version_info(ui_scale: f32, pixels_per_point: f32) -> String {
    let commit = if COMMIT.is_empty() { "unknown" } else { COMMIT };
    format!(
        "psst-egui {VERSION}\ncommit: {commit}\nos: {} {}\nsession: {}\nui scale: {ui_scale:.2} (pixels per point {pixels_per_point:.2})\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        session_kind(),
    )
}
