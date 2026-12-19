//! The local Home landing page.

use crate::app::App;
use crate::i18n::gettext;
use crate::model::Action;
use crate::theme::{self, Icon};

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    ui.add_space(6.0);
    let greeting = crate::util::greeting(app.locale);
    theme::text(ui, greeting.as_ref(), theme::bold(30.0), palette.text);
    ui.add_space(12.0);
    if theme::soft_button(
        ui,
        &palette,
        Some(Icon::Search),
        &gettext(app.locale, "Search"),
        false,
    )
    .clicked()
    {
        app.actions.push(Action::FocusSearch);
    }
}
