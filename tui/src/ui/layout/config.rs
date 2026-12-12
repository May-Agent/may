//! Provider / model / preferences configuration screen and its sections.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, List, ListItem, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation as _;

use super::super::super::app::App;
use super::super::super::state::{ConfigEditMode, ConfigSection, ConfigTextTarget};
use super::super::band::panel;
use super::{centered_rect, display_width_prefix};

/// A secret field's text: one `*` per grapheme the cursor steps over.
fn masked(value: &str) -> String {
    value.graphemes(true).map(|_| '*').collect()
}

/// Cells of the masked text before the byte offset `at`.
fn masked_width_before(value: &str, at: usize) -> usize {
    value
        .get(..at)
        .map_or(0, |before| before.graphemes(true).count())
}

pub(super) fn render_config_screen(frame: &mut Frame, area: Rect, app: &App) {
    // Guard: need minimum size to render safely
    if area.width < 40 || area.height < 15 {
        let msg = Paragraph::new("Terminal too small")
            .style(Style::default().fg(Color::Red))
            .alignment(ratatui::layout::Alignment::Center);
        frame.render_widget(msg, area);
        return;
    }

    let state = &app.config_state;

    // Layout: Header (tabs) | Content | Help
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1), // Tab bar
            Constraint::Min(5),    // Content
            Constraint::Length(1), // Help
        ])
        .split(area);

    // Tab bar
    let tabs: Vec<Span> = ConfigSection::ALL
        .iter()
        .map(|s| {
            if *s == state.section {
                Span::styled(
                    format!(" [{}] ", s.name()),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )
            } else {
                Span::styled(format!(" {} ", s.name()), Style::default().fg(Color::White))
            }
        })
        .collect();
    let tab_line = Line::from(
        vec![Span::styled("Settings: ", Style::default().fg(Color::Cyan))]
            .into_iter()
            .chain(tabs)
            .collect::<Vec<_>>(),
    );
    frame.render_widget(Paragraph::new(tab_line), chunks[0]);

    // Content based on section
    match state.section {
        ConfigSection::Providers => render_providers_section(frame, chunks[1], app),
        ConfigSection::Models => render_models_section(frame, chunks[1], app),
        ConfigSection::Preferences => render_preferences_section(frame, chunks[1], app),
    }

    // Help text
    let help_text = if state.is_editing() {
        "Enter: save | Esc: cancel"
    } else {
        "Tab: switch section | j/k: navigate | Enter: edit | c: cache lifetime | d: delete | Esc: close"
    };
    let help = Paragraph::new(help_text)
        .style(Style::default().fg(Color::DarkGray))
        .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(help, chunks[2]);
}

/// Render providers section content.
pub(super) fn render_providers_section(frame: &mut Frame, area: Rect, app: &App) {
    let state = &app.config_state;

    // Build provider list
    let mut items: Vec<ListItem> = state
        .provider_ids
        .iter()
        .enumerate()
        .map(|(idx, id)| {
            let prefix = if idx == state.selected { "> " } else { "  " };
            let instance = app.config.provider.get(id);
            let status = instance.map_or_else(
                || "(unknown)".to_string(),
                |inst| {
                    // For custom providers, show base_url
                    inst.base_url.as_ref().map_or_else(
                        || {
                            inst.api_key.as_ref().map_or_else(
                                || {
                                    if id == "copilot" {
                                        "(OAuth)".to_string()
                                    } else {
                                        "(no API key)".to_string()
                                    }
                                },
                                |key| {
                                    let masked: String =
                                        key.chars().take(4).collect::<String>() + "****";
                                    format!("{masked} (configured)")
                                },
                            )
                        },
                        |base_url| {
                            // Truncate URL safely (unicode-safe)
                            const URL_DISPLAY_MAX_CHARS: usize = 27;

                            match base_url.char_indices().nth(URL_DISPLAY_MAX_CHARS) {
                                Some((pos, _)) => format!("{}...", &base_url[..pos]),
                                None => base_url.clone(),
                            }
                        },
                    )
                },
            );
            let lifetime = instance.map_or_else(String::new, |inst| {
                format!("  cache {}", inst.cache_lifetime)
            });
            let text = format!("{prefix}{id:<20} {status}{lifetime}");
            let style = if idx == state.selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(ratatui::style::Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(text).style(style)
        })
        .collect();

    // Add "Add provider..." item
    let add_prefix = if state.selected >= state.provider_ids.len() {
        "> "
    } else {
        "  "
    };
    let add_style = if state.selected >= state.provider_ids.len() {
        Style::default()
            .fg(Color::Green)
            .add_modifier(ratatui::style::Modifier::BOLD)
    } else {
        Style::default().fg(Color::Green)
    };
    items.push(ListItem::new(format!("{add_prefix}+ Add provider...")).style(add_style));

    // If in list selection mode, show provider type selector overlay
    if let ConfigEditMode::List {
        items: list_items,
        selected,
    } = &state.edit_mode
    {
        let popup_area = centered_rect(50, 60, area);
        frame.render_widget(Clear, popup_area);

        let list_items: Vec<ListItem> = list_items
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                let prefix = if idx == *selected { "> " } else { "  " };
                let style = if idx == *selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(ratatui::style::Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                ListItem::new(format!("{prefix}{name}")).style(style)
            })
            .collect();

        let list = List::new(list_items).block(panel(
            Some(Span::raw("Select Provider Type")),
            Color::Cyan,
            app.band_bg,
        ));
        frame.render_widget(list, popup_area);
        return;
    }

    // If in custom provider edit mode, show form overlay
    if let ConfigEditMode::CustomProvider {
        focused_field,
        name,
        base_url,
        api_key,
        cursor,
        ..
    } = &state.edit_mode
    {
        let popup_area = centered_rect(60, 40, area);
        frame.render_widget(Clear, popup_area);

        // Split into 3 input fields + instructions
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(3), // Name
                Constraint::Length(3), // Base URL
                Constraint::Length(3), // API Key
                Constraint::Min(1),    // Instructions
            ])
            .split(popup_area);

        // Helper to render a field
        let render_field = |frame: &mut Frame,
                            area: Rect,
                            label: &str,
                            value: &str,
                            is_focused: bool,
                            mask: bool| {
            let display = if mask {
                masked(value)
            } else {
                value.to_string()
            };
            let style = if is_focused {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::White)
            };
            let accent = if is_focused {
                Color::Yellow
            } else {
                Color::Gray
            };
            let block = panel(Some(Span::raw(label)), accent, app.band_bg);
            let paragraph = Paragraph::new(display).style(style).block(block);
            frame.render_widget(paragraph, area);
        };

        render_field(
            frame,
            chunks[0],
            "Name (ID)",
            name,
            *focused_field == 0,
            false,
        );
        render_field(
            frame,
            chunks[1],
            "Base URL",
            base_url,
            *focused_field == 1,
            false,
        );
        render_field(
            frame,
            chunks[2],
            "API Key (optional)",
            api_key,
            *focused_field == 2,
            true,
        );

        // IME anchor at the caret of the focused field (masked fields
        // show one `*` per grapheme).
        let (value, field_area, is_masked) = match *focused_field {
            0 => (name, chunks[0], false),
            1 => (base_url, chunks[1], false),
            _ => (api_key, chunks[2], true),
        };
        let text_w = if is_masked {
            masked_width_before(value, *cursor)
        } else {
            display_width_prefix(value, *cursor)
        };
        let caret_x = field_area.x + 1 + u16::try_from(text_w).unwrap_or(u16::MAX);
        frame.set_cursor_position((
            caret_x.min(field_area.right().saturating_sub(2)),
            field_area.y + 1,
        ));

        let instructions =
            Paragraph::new("Tab/↓↑ to switch fields · Enter to save · Esc to cancel")
                .style(Style::default().fg(Color::DarkGray))
                .alignment(ratatui::layout::Alignment::Center);
        frame.render_widget(instructions, chunks[3]);

        // Fill the popup behind the fields
        let block = panel(
            Some(Span::raw("Add Custom Provider")),
            Color::Cyan,
            app.band_bg,
        );
        frame.render_widget(block, popup_area);
        return;
    }

    // If in text edit mode, show edit overlay
    if let Some((input, cursor)) = state.edit_text() {
        // The cache lifetime row edits a duration, not a secret: show the
        // text under its own label instead of masking it as an API key.
        let (label, display, caret_width) = match state.text_target {
            ConfigTextTarget::CacheLifetime => (
                "Cache lifetime",
                input.to_string(),
                unicode_width::UnicodeWidthStr::width(&input[..cursor]),
            ),
            ConfigTextTarget::Primary => {
                ("API Key", masked(input), masked_width_before(input, cursor))
            }
        };
        items[state.selected] = ListItem::new(format!("  {label}: {display}"))
            .style(Style::default().fg(Color::Yellow));

        // IME anchor at the caret inside the selected row.
        let row = area.y + 1 + u16::try_from(state.selected).unwrap_or(u16::MAX);
        if row < area.bottom().saturating_sub(1) {
            let caret_x = area.x + 12 + u16::try_from(caret_width).unwrap_or(u16::MAX);
            frame.set_cursor_position((caret_x.min(area.right().saturating_sub(2)), row));
        }
    }

    let list = List::new(items).block(panel(
        Some(Span::raw("Manage LLM providers")),
        Color::Cyan,
        app.band_bg,
    ));
    frame.render_widget(list, area);
}

/// Format a `ModelSelector` list as styled spans: `<name> [provider]` with
/// `[provider]` in `DarkGray`.
fn selector_list_spans(
    entries: &[may_protocol::model_selector::ModelSelector],
    primary_style: Style,
    provider_style: Style,
) -> Vec<Span<'static>> {
    if entries.is_empty() {
        return vec![Span::styled("(not set)", primary_style)];
    }
    let mut spans = Vec::new();
    for (i, selector) in entries.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(", ", primary_style));
        }
        spans.extend(super::model_selector_spans(
            &selector.to_string(),
            primary_style,
            provider_style,
        ));
    }
    spans
}

/// Format a `TierModel` list as styled spans: `<name> [provider]` (with
/// optional `#effort` and `[provider]` in `DarkGray`).
fn tier_model_spans(
    entries: &[may_protocol::model_selector::TierModel],
    primary_style: Style,
    provider_style: Style,
) -> Vec<Span<'static>> {
    if entries.is_empty() {
        return vec![Span::styled("(not set)", primary_style)];
    }
    let mut spans = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(", ", primary_style));
        }
        let label = may_providers::models::model_display_name(entry.model.model_id())
            .unwrap_or_else(|| entry.model.model_id());
        let name = entry.effort.map_or_else(
            || label.to_string(),
            |effort| {
                format!(
                    "{label}#{}",
                    may_protocol::model_selector::reasoning_effort_label(effort)
                )
            },
        );
        spans.push(Span::styled(name, primary_style));
        spans.push(Span::styled(
            format!(" [{}]", entry.model.provider_id()),
            provider_style,
        ));
    }
    spans
}

/// Render models section content.
pub(super) fn render_models_section(frame: &mut Frame, area: Rect, app: &App) {
    let state = &app.config_state;
    let config = &app.config;

    let tier_names = [
        "Advanced",
        "Balanced",
        "Fast",
        "Image Generation",
        "Compaction",
    ];
    let provider_style = Style::default().fg(Color::DarkGray);

    let mut items: Vec<ListItem> = tier_names
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            let prefix = if idx == state.selected { "> " } else { "  " };
            let style = if idx == state.selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(ratatui::style::Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let mut spans = vec![Span::styled(format!("{prefix}{name:<20} "), style)];
            match idx {
                0 => spans.extend(tier_model_spans(
                    &config.models.advanced,
                    style,
                    provider_style,
                )),
                1 => spans.extend(tier_model_spans(
                    &config.models.balanced,
                    style,
                    provider_style,
                )),
                2 => spans.extend(tier_model_spans(&config.models.fast, style, provider_style)),
                3 => spans.extend(selector_list_spans(
                    &config.models.image_generation,
                    style,
                    provider_style,
                )),
                _ => match &config.models.compaction_model {
                    Some(selector) => spans.extend(super::model_selector_spans(
                        &selector.to_string(),
                        style,
                        provider_style,
                    )),
                    None => spans.push(Span::styled("(not set)", style)),
                },
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    // If in text edit mode, show edit overlay
    if let Some((input, cursor)) = state.edit_text() {
        items[state.selected] =
            ListItem::new(format!("  {}: {}", tier_names[state.selected], input))
                .style(Style::default().fg(Color::Yellow));

        // IME anchor at the caret inside the selected row.
        let row = area.y + 1 + u16::try_from(state.selected).unwrap_or(u16::MAX);
        if row < area.bottom().saturating_sub(1) {
            let prefix = 5 + tier_names[state.selected].len();
            let caret_x = area.x
                + u16::try_from(prefix + display_width_prefix(input, cursor)).unwrap_or(u16::MAX);
            frame.set_cursor_position((caret_x.min(area.right().saturating_sub(2)), row));
        }
    }

    let list = List::new(items).block(panel(
        Some(Span::raw("Configure model preferences by tier")),
        Color::Cyan,
        app.band_bg,
    ));
    frame.render_widget(list, area);
}

/// Render preferences section content.
pub(super) fn render_preferences_section(frame: &mut Frame, area: Rect, app: &App) {
    let state = &app.config_state;
    let config = &app.config;

    let pref_names = [
        "Max iterations",
        "Warn on model change",
        "Show decode speed",
        "Job pool size",
        "Tool descriptions",
    ];
    let pref_values: Vec<String> = vec![
        if config.max_iterations == 0 {
            "unlimited".to_string()
        } else {
            config.max_iterations.to_string()
        },
        config.preferences.warn_on_model_change.to_string(),
        config.preferences.show_decode_speed.to_string(),
        config.sandbox.job_pool_size.map_or_else(
            || format!("auto ({})", may_config::jobserver::default_pool_size()),
            |size| size.to_string(),
        ),
        config.preferences.tool_description_mode.label().to_string(),
    ];

    let mut items: Vec<ListItem> = pref_names
        .iter()
        .zip(pref_values.iter())
        .enumerate()
        .map(|(idx, (name, value))| {
            let prefix = if idx == state.selected { "> " } else { "  " };
            let text = format!("{prefix}{name:<25} {value}");
            let style = if idx == state.selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(ratatui::style::Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(text).style(style)
        })
        .collect();

    // If in text edit mode for the selected row
    if let Some((input, cursor)) = state.edit_text()
        && let Some(name) = pref_names.get(state.selected)
    {
        items[state.selected] = ListItem::new(format!("> {name:<25} {input}"))
            .style(Style::default().fg(Color::Yellow));

        // IME anchor at the caret inside the edited row.
        let caret_x =
            area.x + 29 + u16::try_from(display_width_prefix(input, cursor)).unwrap_or(u16::MAX);
        let row = u16::try_from(state.selected).unwrap_or(u16::MAX);
        frame.set_cursor_position((
            caret_x.min(area.right().saturating_sub(2)),
            area.y + 1 + row,
        ));
    }

    let list = List::new(items).block(panel(
        Some(Span::raw("General preferences")),
        Color::Cyan,
        app.band_bg,
    ));
    frame.render_widget(list, area);
}

#[cfg(test)]
mod tests {
    use super::{masked, masked_width_before};

    #[test]
    fn a_secret_is_masked_one_star_per_grapheme() {
        assert_eq!(masked("你好世界"), "****");
        assert_eq!(masked("こんにちは"), "*****");
        assert_eq!(masked("안녕하세요"), "*****");
        assert_eq!(masked("a👍🏽e\u{301}"), "***");
        assert_eq!(masked(""), "");
    }

    #[test]
    fn the_masked_caret_counts_graphemes_before_the_byte_offset() {
        let key = "a👍🏽한";
        assert_eq!(masked_width_before(key, 0), 0);
        assert_eq!(masked_width_before(key, 1), 1);
        assert_eq!(masked_width_before(key, 1 + 8), 2);
        assert_eq!(masked_width_before(key, key.len()), 3);
        // Off a char boundary there is nothing to count.
        assert_eq!(masked_width_before(key, 2), 0);
    }
}
