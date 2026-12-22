//! Main layout for the TUI.

mod config;
mod effort;
mod pickers;
mod popups;
mod sidebar;

use self::config::render_config_screen;
use self::effort::render_effort_select_popup;
use self::pickers::{
    connect_picker_rows, render_connect_picker, render_file_picker_popup,
    render_profile_select_popup, render_resume_picker, render_session_popup,
};
use self::popups::{render_cloud_popup, render_mcp_popup, render_skill_popup, render_ssh_popup};

use ratatui::{
    buffer::CellDiffOption,
    prelude::*,
    widgets::{Block, Clear, LineGauge, List, ListItem, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use super::band::panel;
use super::wrap::WrappedParagraph;

use ratatui::Frame;

use super::super::app::{App, ImageRegion};
use super::super::completion::CompletionMode;
use super::super::state::{
    AppMode, AskUserState, BtwState, ChatgptAuthStatus, CopilotAuthStatus, GrokAuthStatus,
    JobDetailState, JobDetailTarget, LOGIN_PROVIDERS, OpenrouterAuthStatus, ProgressState,
    QuotioAuthStatus, QuotioAuthStep, RewindState,
};
use super::chat::{self, InputContext, QueueContext, StatusContext, UnifiedRenderContext};

/// Render the main layout.
pub fn render(frame: &mut Frame, app: &mut App) {
    let render_start = std::time::Instant::now();
    let area = frame.area();

    // Full-screen flows. Everything else is a bottom sheet over the
    // still-visible chat (see `sheet_height`).
    match &app.mode {
        // The settings screen is a multi-pane editor (section tabs, provider
        // list, per-field editors, model tiers) that needs the whole screen;
        // a sheet would leave its panes a few rows tall.
        AppMode::Config => {
            render_config_screen(frame, area, app);
            return;
        }
        // Picks a model for a tier *inside* the settings screen, over it.
        AppMode::TierModelPicker => {
            render_config_screen(frame, area, app);
            render_tier_model_picker(frame, area, app);
            return;
        }
        // The OAuth device/browser flows are steps of the settings screen
        // (entered from a provider there and returning to it), so they keep
        // its full-screen frame rather than popping a sheet over the chat.
        AppMode::CopilotAuth => {
            render_copilot_auth_screen(frame, area, app);
            return;
        }
        AppMode::ChatgptAuth => {
            render_chatgpt_auth_screen(frame, area, app);
            return;
        }
        AppMode::Login => {
            render_login_screen(frame, area, app);
            return;
        }
        AppMode::ForgeAuth => {
            render_forge_auth_screen(frame, area, app);
            return;
        }
        AppMode::GrokAuth => {
            render_grok_auth_screen(frame, area, app);
            return;
        }
        AppMode::OpenrouterAuth => {
            render_openrouter_auth_screen(frame, area, app);
            return;
        }
        AppMode::QuotioAuth => {
            render_quotio_auth_screen(frame, area, app);
            return;
        }
        _ => {}
    }

    // The right sidebar takes a column of wide terminals and shares the same
    // bottom outer margin as the chat column so its bottom edge aligns with
    // the input band; the chat and its sheets sit beside it with matching
    // outer margins on the left, right (before the sidebar or terminal edge)
    // and bottom.
    let (column_outer, sidebar_area) = if app.sidebar.visible_at(area.width) {
        let width = crate::sidebar::SidebarState::width_for(area.width);
        let v_pad = super::band::v_padding(area.height);
        (
            Rect {
                width: area.width.saturating_sub(width),
                ..area
            },
            Some(Rect {
                x: area.x + area.width - width,
                width,
                height: area.height - v_pad,
                ..area
            }),
        )
    } else {
        (area, None)
    };
    let column = super::band::outer_inset(column_outer);
    // A sheet replaces the input line at the bottom of the chat column and
    // takes only the rows it needs; the chat keeps the rows above it.
    let sheet_area = sheet_height(app, column).map(|height| Rect {
        y: column.y + column.height - height,
        height,
        ..column
    });

    // Image fetches are scheduled on the event tick, not per frame — the
    // keys come from this layout after `chat_layout.sync` below.
    let t = std::time::Instant::now();
    app.frame_stats.image_scan = t.elapsed();

    // Build pending steer banner and queued message previews
    let pending_steer = app
        .queue
        .pending_steer()
        .map(|message| message.content.as_str());
    let queue_messages: Vec<String> = app
        .queue
        .queued_iter()
        .filter(|message| message.is_user_visible())
        .map(|message| {
            let label = match message.delivery_mode {
                may_protocol::session_runtime::PendingUserMessageMode::Steer => "[steer] ",
                may_protocol::session_runtime::PendingUserMessageMode::Queue => "[queue] ",
            };
            let mut preview = String::from(label);
            preview.push_str(message.content.as_str());
            preview
        })
        .collect();

    // Build usage info for status
    let usage_info = app.usage.as_ref().and_then(|u| {
        u.prompt_tokens
            .map(|pt| (u64::from(pt), app.context_window.map(u64::from)))
    });

    // Decode rate for the status bar: live while a response streams, then
    // frozen at the finished turn's average until the next turn resets it.
    let decode_rate = app
        .config
        .preferences
        .show_decode_speed
        .then(|| app.decode_meter.rate())
        .flatten();

    let images_supported = app.supports_images();
    let chat_area = Rect {
        height: column.height - sheet_area.map_or(0, |sheet| sheet.height),
        ..column
    };
    // The chat, its selection, links and images live inside the horizontal
    // padding; the band paints across `chat_area`.
    let content_area = super::band::inset(chat_area);
    app.chat_area = content_area;

    let running_shells = app
        .jobs
        .iter()
        .filter(|job| matches!(job.status, aither_sandbox::JobStatus::Running))
        .count();

    // Working directory shown in the status bar (`~` for the user home).
    let cwd_label = app.cwd_label();

    // Image blocks intersecting the view, collected while rendering.
    let mut image_positions: Vec<chat::ImagePlacement> = Vec::new();

    let scroll = app.scroll;
    let model_display = app.model_display();
    // A notice wins; otherwise the hovered link or pipeline stage shows its target.
    let status_message = app
        .status_text()
        .map(str::to_string)
        .or_else(|| app.hovered_link().map(|hit| hit.display()))
        .or_else(|| app.hovered_stage().map(|hit| hit.status_hint()));

    // Render everything in a single unified scrollable area
    app.frame_stats.chat = chat::render_unified(
        frame,
        chat_area,
        &app.chat,
        &mut app.chat_layout,
        scroll,
        UnifiedRenderContext {
            selected_tool: app.selected_tool.as_deref(),
            content_height_out: Some(&app.content_height),
            view_height_out: Some(&app.view_height),
            input_ctx: sheet_area.is_none().then_some(InputContext {
                input: &app.input,
                cursor: app.cursor,
                attachments: &app.attachments,
                suggestion: crate::app::visible_suggestion(
                    app.prompt_suggestion.as_ref(),
                    &app.input,
                    app.session_manager
                        .current()
                        .map(|session| session.id.as_str()),
                ),
                greeting: app.new_year.greeting().then_some(crate::new_year::GREETING),
            }),
            input_caret_active: matches!(app.mode, AppMode::Chat),
            queue_ctx: if pending_steer.is_none() && queue_messages.is_empty() {
                None
            } else {
                Some(QueueContext {
                    steer: pending_steer,
                    messages: &queue_messages,
                })
            },
            status_ctx: Some(StatusContext {
                model: &model_display,
                usage: usage_info,
                compaction: app.compaction,
                context_policy: app.config.context.policy(),
                queue_count: app.queue.len(),
                open_questions: app.open_question_count,
                execution_mode: app.session_runtime.execution_mode.clone(),
                fusion_active_agent: app.session_runtime.fusion_active_agent,
                yolo: app.session_runtime.yolo,
                memory_off: app.session_runtime.memory_off,
                shells: running_shells,
                subagents: app.subagents.len(),
                decode_rate,
                status_message: status_message.as_deref(),
                cwd: cwd_label.as_str(),
                activity: app.processing.then_some(chat::ActivityContext {
                    phase: app.activity_phase,
                    tokens: app.decode_meter.tokens(),
                }),
                spinner_frame: app.spinner_frame,
                index_coverage: app.index_coverage.as_ref(),
                index_failed: app.index_failed,
                index_loading: app.index_loading,
            }),
            images_supported,
            // The sidebar shows the task tree; the inline block would repeat it.
            hide_todos: sidebar_area.is_some(),
            image_positions_out: Some(&mut image_positions),
            spinner_frame: app.spinner_frame,
            band_bg: app.band_bg,
            sandbox_dir: app
                .session_manager
                .current()
                .map(|session| session.sandbox_dir.as_path()),
        },
    );
    // The plain mirror is read back from the cached layout on demand.
    app.frame_stats.plain_lines = std::time::Duration::ZERO;

    let t = std::time::Instant::now();
    if app.selection.is_some() {
        render_text_selection_overlay(frame, content_area, app);
    }

    // Render images as overlays at their scroll-adjusted positions. Images
    // never paint under a popup or the zoom view: a protocol image drawn
    // and then overwritten in the same frame loses its one-time kitty
    // transmission, and sixel/iTerm2 pixels would bleed through the popup.
    app.image_regions.clear();
    if images_supported
        && app.image_support.is_some()
        && !image_positions.is_empty()
        && !matches!(app.mode, AppMode::ImageView(_))
    {
        let mut occluders: Vec<Rect> = Vec::new();
        if let Some(rect) = completion_overlay_rect(app, content_area) {
            occluders.push(rect);
        }
        render_inline_images(
            frame,
            content_area,
            &mut app.image_cache,
            &mut app.image_regions,
            &image_positions,
            &occluders,
            &app.event_tx,
        );
    }

    if let Some(sidebar) = sidebar_area {
        sidebar::render_sidebar(frame, sidebar, app);
    } else {
        app.sidebar.area = Rect::default();
        app.sidebar.view = crate::sidebar::SidebarView::default();
    }
    if let Some(sheet) = sheet_area {
        render_sheet(frame, sheet, app);
    }

    // Render completion overlay if active (always on top)
    if app.completion.is_active() && !app.completion.is_empty() {
        render_completion_overlay(frame, content_area, app);
    }

    // The zoomed image overlay sits above everything else.
    if matches!(app.mode, AppMode::ImageView(_)) {
        render_image_view(frame, area, app);
    } else {
        app.image_view_area = None;
    }

    // Fireworks play over the chat and leave nothing behind: the next frame
    // repaints the chat from its unchanged state.
    if let Some(fireworks) = app.new_year.fireworks() {
        fireworks.paint(frame.buffer_mut(), content_area);
    }

    // Last, so a popup or image drawn over a link or stage is left alone.
    if matches!(app.mode, AppMode::Chat) {
        let top = app.effective_scroll();
        let stage_runs =
            app.chat_layout
                .stage_runs(top, content_area.height as usize, content_area);
        let hovered_stage = app.hovered_stage().map(|hit| (hit.entry, hit.target.step));
        chat::paint_hovered_stage(frame.buffer_mut(), &stage_runs, hovered_stage);

        let runs = app
            .chat_layout
            .link_runs(top, content_area.height as usize, content_area);
        let hovered = app
            .hovered_link()
            .filter(|_| app.link_open_modifier_active())
            .map(|hit| hit.id);
        super::links::paint(frame.buffer_mut(), &runs, hovered);
    }

    app.frame_stats.overlay = t.elapsed();
    app.frame_stats.total = render_start.elapsed();
}

/// Rows the chat keeps above a sheet whenever the column has them.
const MIN_CHAT_ROWS: u16 = 6;

/// Height of the bottom sheet the current mode shows in `column`, or
/// `None` for modes without one. Each sheet asks for the rows its content
/// needs; the result is capped so the chat keeps at least
/// [`MIN_CHAT_ROWS`] (and at most 60% of the column goes to the sheet,
/// 80% for the tool and job detail views), and sheets whose content is
/// longer scroll inside.
fn sheet_height(app: &App, column: Rect) -> Option<u16> {
    let full = column.height;
    let pct =
        |percent: u16| u16::try_from(u32::from(full) * u32::from(percent) / 100).unwrap_or(full);
    let rows = |count: usize| u16::try_from(count).unwrap_or(u16::MAX);
    let (wanted, cap) = match &app.mode {
        AppMode::AskUser(state) => (
            ask_user_rows(state, column.width)
                .saturating_add(blocked_rows(&blocked_titles(app, &state.request_id))),
            pct(60),
        ),
        AppMode::SessionSelect => (
            rows(app.filtered_sessions().len() * 2 + 10).max(14),
            pct(70),
        ),
        AppMode::FilePicker => (
            rows(
                app.file_picker
                    .as_ref()
                    .map_or(0, crate::ui::file_picker::FilePicker::match_count)
                    + 6,
            )
            .max(10),
            pct(60),
        ),
        AppMode::Help => (rows(help_text().lines().count() + 2), pct(70)),
        AppMode::ToolDetail => (full, pct(80)),
        AppMode::ModelSelect => (rows(app.filtered_model_select().len() + 6).min(16), pct(60)),
        AppMode::EffortSelect => (rows(effort::ROWS + 1), pct(70)),
        AppMode::McpManage | AppMode::SshManage | AppMode::SkillManage => {
            (pct(60).max(12), pct(70))
        }
        AppMode::CloudManage => (rows(9), pct(70)),
        AppMode::ProfileSelect => (rows(app.profiles.len() + 2), pct(60)),
        AppMode::Rewind(state) => (rows(state.targets.len() * 2 + 4).min(18), pct(60)),
        AppMode::ResumePicker(state) => (
            if state.loading {
                8
            } else {
                rows(state.filtered().len() * 2 + 8).max(12)
            },
            pct(70),
        ),
        AppMode::Connect(state) => (rows(connect_picker_rows(state)).max(6), pct(70)),
        AppMode::Jobs => (
            rows(crate::reducer::jobs_rows(app).len() * 2 + 3).max(6),
            pct(60),
        ),
        AppMode::JobDetail(_) | AppMode::Bots(_) => (pct(80), pct(80)),
        AppMode::Btw(state) => (if !state.loading && !state.done { 5 } else { 14 }, pct(60)),
        AppMode::Progress(_) => (16, pct(60)),
        AppMode::PermissionConfirm(state) => (
            rows(
                state.shown_reading().map_or_else(
                    || {
                        let summary_row = usize::from(
                            !state.show_script
                                && state
                                    .request
                                    .reading
                                    .as_ref()
                                    .and_then(|r| r.summary())
                                    .is_some(),
                        );
                        confirm_body_rows(state.request.script.as_str(), column.width) + summary_row
                    },
                    chat::reading_line_count,
                ) + 9,
            ),
            pct(70),
        ),
        AppMode::WorkspaceConfirm(state) => (
            rows(confirm_body_rows(&state.reason, column.width) + 9),
            pct(70),
        ),
        AppMode::QuitConfirm(_) => (9, pct(70)),
        mode @ (AppMode::LaunchGrant(_) | AppMode::RepoTrust(_)) => {
            (rows(gate_sheet_rows(mode)), pct(60))
        }
        AppMode::Chat
        | AppMode::ImageView(_)
        | AppMode::Config
        | AppMode::TierModelPicker
        | AppMode::CopilotAuth
        | AppMode::ChatgptAuth
        | AppMode::Login
        | AppMode::ForgeAuth
        | AppMode::GrokAuth
        | AppMode::OpenrouterAuth
        | AppMode::QuotioAuth => return None,
    };
    Some(fit_sheet(wanted, cap, full))
}

/// Rows a sheet that wants `wanted` rows gets in a `full`-row column: at
/// most `cap`, leaving the chat [`MIN_CHAT_ROWS`] when the column has
/// them; a tiny column still gives the sheet up to five rows.
fn fit_sheet(wanted: u16, cap: u16, full: u16) -> u16 {
    let limit = cap
        .min(full.saturating_sub(MIN_CHAT_ROWS))
        .max(full.min(5))
        .max(3);
    wanted.clamp(3, limit).min(full)
}

/// Wrapped rows of a confirm dialog's free-text field.
fn confirm_body_rows(text: &str, width: u16) -> usize {
    let width = usize::from(width.saturating_sub(4)).max(1);
    text.lines()
        .map(|line| (UnicodeWidthStr::width(line) + 2).div_ceil(width).max(1))
        .sum::<usize>()
        .max(1)
}

/// Render the current mode's bottom sheet into `sheet`.
fn render_sheet(frame: &mut Frame, sheet: Rect, app: &App) {
    frame.render_widget(Clear, sheet);
    match &app.mode {
        AppMode::AskUser(state) => render_ask_user(
            frame,
            sheet,
            state,
            &blocked_titles(app, &state.request_id),
            app.band_bg,
        ),
        AppMode::SessionSelect => render_session_popup(frame, sheet, app),
        AppMode::FilePicker => render_file_picker_popup(frame, sheet, app),
        AppMode::Help => render_help_popup(frame, sheet, app.help_scroll, app.band_bg),
        AppMode::ToolDetail => render_tool_detail_popup(frame, sheet, app),
        AppMode::ModelSelect => render_model_select_popup(frame, sheet, app),
        AppMode::EffortSelect => render_effort_select_popup(frame, sheet, app),
        AppMode::McpManage => render_mcp_popup(frame, sheet, app),
        AppMode::SshManage => render_ssh_popup(frame, sheet, app),
        AppMode::CloudManage => render_cloud_popup(frame, sheet, app),
        AppMode::SkillManage => render_skill_popup(frame, sheet, app),
        AppMode::ProfileSelect => render_profile_select_popup(frame, sheet, app),
        AppMode::Rewind(state) => render_rewind_popup(frame, sheet, state, app.band_bg),
        AppMode::ResumePicker(state) => render_resume_picker(frame, sheet, state, app.band_bg),
        AppMode::Connect(state) => {
            render_connect_picker(frame, sheet, state, app.spinner_frame, app.band_bg);
        }
        AppMode::Jobs => render_jobs_panel(frame, sheet, app),
        AppMode::JobDetail(state) => {
            render_job_detail(
                frame,
                sheet,
                state,
                &app.chat.assets().highlighting,
                app.band_bg,
            );
        }
        AppMode::Bots(state) => render_bots_panel(frame, sheet, state, app.band_bg),
        AppMode::Btw(state) => render_btw_popup(frame, sheet, state, app.band_bg),
        AppMode::Progress(state) => render_progress_popup(frame, sheet, state, app.band_bg),
        AppMode::PermissionConfirm(state) => {
            render_permission_confirm(
                frame,
                sheet,
                state,
                &app.chat.assets().highlighting,
                app.session_manager
                    .current()
                    .map(|session| session.sandbox_dir.as_path()),
                app.band_bg,
            );
        }
        AppMode::WorkspaceConfirm(state) => {
            render_workspace_confirm(frame, sheet, &state.path, &state.reason, app.band_bg);
        }
        AppMode::QuitConfirm(_) => render_quit_confirm(frame, sheet, app.band_bg),
        mode @ (AppMode::LaunchGrant(_) | AppMode::RepoTrust(_)) => {
            render_gate_sheet(frame, sheet, mode, app.band_bg);
        }
        _ => {}
    }
}

/// Margin around the zoom overlay so click-outside still has a target and
/// the dimmed chat shows as a ring.
const IMAGE_VIEW_MARGIN: u16 = 2;
/// Left + right border cells.
const IMAGE_VIEW_H_CHROME: u16 = 2;
/// Top + bottom border plus the caption row.
const IMAGE_VIEW_V_CHROME: u16 = 3;
const IMAGE_VIEW_TITLE: &str = " Image (Esc or click outside to close) ";
/// Near-black veil painted over `Color::Reset` backgrounds.
const IMAGE_VIEW_VEIL: Color = Color::Rgb(10, 10, 12);

fn image_view_frame(bg: Option<Color>) -> Block<'static> {
    panel(Some(Span::raw(IMAGE_VIEW_TITLE)), Color::Cyan, bg)
}

/// Largest rect the image can occupy: the screen minus the overlay margin,
/// the frame border, and the caption row.
fn image_view_max_content(area: Rect) -> Rect {
    let popup = area.inner(Margin {
        horizontal: IMAGE_VIEW_MARGIN,
        vertical: IMAGE_VIEW_MARGIN,
    });
    let inner = image_view_frame(None).inner(popup);
    Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: inner.height.saturating_sub(1),
    }
}

/// Frame sized to `image_width`×`image_height`, growing for the title if
/// needed, clamped to the margin box and centered on `area`.
fn image_view_popup(area: Rect, image_width: u16, image_height: u16) -> Rect {
    let max = area.inner(Margin {
        horizontal: IMAGE_VIEW_MARGIN,
        vertical: IMAGE_VIEW_MARGIN,
    });
    let title_min = u16::try_from(UnicodeWidthStr::width(IMAGE_VIEW_TITLE))
        .unwrap_or(u16::MAX)
        .saturating_add(IMAGE_VIEW_H_CHROME);
    let width = image_width
        .saturating_add(IMAGE_VIEW_H_CHROME)
        .max(title_min)
        .min(max.width);
    let height = image_height
        .saturating_add(IMAGE_VIEW_V_CHROME)
        .min(max.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

/// Slightly darken every cell in `area`. Skip protocol cells — those hold
/// kitty/sixel payloads the terminal paints itself.
fn dim_area(buf: &mut Buffer, area: Rect) {
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            if cell.diff_option == CellDiffOption::Skip {
                continue;
            }
            cell.fg = dim_color(cell.fg);
            cell.bg = dim_bg(cell.bg);
            cell.modifier.insert(Modifier::DIM);
        }
    }
}

fn dim_bg(color: Color) -> Color {
    match color {
        Color::Reset => IMAGE_VIEW_VEIL,
        other => dim_color(other),
    }
}

fn dim_color(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) => Color::Rgb(dim_channel(r), dim_channel(g), dim_channel(b)),
        Color::White | Color::Gray => Color::DarkGray,
        Color::LightRed => Color::Red,
        Color::LightGreen => Color::Green,
        Color::LightYellow => Color::Yellow,
        Color::LightBlue => Color::Blue,
        Color::LightMagenta => Color::Magenta,
        Color::LightCyan => Color::Cyan,
        Color::Indexed(index) => Color::Indexed(dim_indexed(index)),
        other => other,
    }
}

fn dim_channel(value: u8) -> u8 {
    // 5/8 of the original: a slight wash, not a blackout.
    u8::try_from(u16::from(value) * 5 / 8).unwrap_or(u8::MAX)
}

const fn dim_indexed(index: u8) -> u8 {
    match index {
        8..=15 => index - 8,
        16..=231 => {
            let n = index - 16;
            let r = n / 36 * 5 / 8;
            let g = (n % 36) / 6 * 5 / 8;
            let b = n % 6 * 5 / 8;
            16 + 36 * r + 6 * g + b
        }
        232..=255 => 232 + (index - 232) * 5 / 8,
        _ => index,
    }
}

/// Render the zoomed image overlay: the image fitted into a frame that hugs
/// it, using nearly the full terminal. The chat behind is slightly dimmed.
/// Esc or a click outside the image closes it.
fn render_image_view(frame: &mut Frame, area: Rect, app: &mut App) {
    let AppMode::ImageView(state) = &app.mode else {
        return;
    };
    let (key, caption) = (state.key.clone(), state.caption.clone());
    if !app.image_cache.contains_key(&key) {
        app.mode = AppMode::Chat;
        return;
    }

    dim_area(frame.buffer_mut(), area);

    let max_content = image_view_max_content(area);
    let fitted = app
        .image_cache
        .get(&key)
        .expect("checked above")
        .fitted(max_content);
    let popup = image_view_popup(area, fitted.width, fitted.height);
    if popup.width == 0 || popup.height == 0 {
        app.image_view_area = None;
        return;
    }

    let block = image_view_frame(app.band_bg);
    let inner = block.inner(popup);
    if inner.width == 0 || inner.height < 2 {
        app.image_view_area = None;
        return;
    }
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let image_area = rows[0];
    let event_tx = app.event_tx.clone();
    let state = app.image_cache.get_mut(&key).expect("checked above");
    let fitted = state.fitted(image_area);
    let draw_area = Rect::new(
        image_area.x + image_area.width.saturating_sub(fitted.width) / 2,
        image_area.y + image_area.height.saturating_sub(fitted.height) / 2,
        fitted.width.min(image_area.width),
        fitted.height.min(image_area.height),
    );
    app.image_view_area = Some(draw_area);
    super::image::render_image(frame, draw_area, state, &key, &event_tx);

    let caption = Paragraph::new(caption)
        .style(Style::default().fg(Color::DarkGray))
        .alignment(Alignment::Center);
    frame.render_widget(caption, rows[1]);
}

fn render_text_selection_overlay(frame: &mut Frame, area: Rect, app: &App) {
    let Some(sel) = app.selection else {
        return;
    };
    let rows = app.chat_layout.plain_len();
    if sel.is_empty() || rows == 0 {
        return;
    }

    let (start, end) = sel.normalized();
    let start_line = start.line.min(rows.saturating_sub(1));
    let end_line = end.line.min(rows.saturating_sub(1));

    let base_scroll = app.effective_scroll();
    let padding = app.chat_layout.top_padding();
    // Only the selected rows inside the view are painted.
    let first_visible = base_scroll.saturating_sub(padding);
    let last_visible = (base_scroll + area.height as usize).saturating_sub(padding);
    for line_idx in start_line.max(first_visible)..=end_line.min(last_visible) {
        let visual_line = padding.saturating_add(line_idx);
        if visual_line < base_scroll {
            continue;
        }

        let y_in_view = visual_line - base_scroll;
        if y_in_view >= area.height as usize {
            continue;
        }

        let line = app.chat_layout.plain_line(line_idx).unwrap_or_default();
        // Selection columns are byte offsets on char boundaries of the line.
        let from = if line_idx == start_line {
            line.floor_char_boundary(start.column)
        } else {
            0
        };
        let to = if line_idx == end_line {
            line.floor_char_boundary(end.column)
        } else {
            line.len()
        };
        if to <= from {
            continue;
        }

        let x0 = display_width_prefix(line, from).min(area.width as usize);
        let x1 = display_width_prefix(line, to).min(area.width as usize);
        if x1 <= x0 {
            continue;
        }

        let rect = Rect::new(
            area.x + u16::try_from(x0).unwrap_or(u16::MAX),
            area.y + u16::try_from(y_in_view).unwrap_or(u16::MAX),
            u16::try_from(x1 - x0).unwrap_or(u16::MAX),
            1,
        );
        frame
            .buffer_mut()
            .set_style(rect, Style::default().bg(Color::Rgb(70, 90, 130)));
    }
}

/// Cells the renderer draws for the text before the byte offset `at`.
pub(super) fn display_width_prefix(text: &str, at: usize) -> usize {
    crate::grapheme::width_before(text, at)
}

/// The help sheet, rendered from the slash command table.
fn help_text() -> String {
    use askama::Template as _;
    crate::slash::HelpScreen::new()
        .render()
        .expect("the help template renders")
}

/// Render the help sheet; `scroll` rows of it are scrolled off the top.
fn render_help_popup(frame: &mut Frame, area: Rect, scroll: u16, bg: Option<Color>) {
    let text = help_text();
    let max_scroll = u16::try_from(text.lines().count())
        .unwrap_or(u16::MAX)
        .saturating_sub(area.height.saturating_sub(2));
    let help = WrappedParagraph::new(text.as_str())
        .block(panel(
            Some(Span::raw("Help (↑↓ scroll · ? or Esc to close)")),
            Color::Cyan,
            bg,
        ))
        .style(Style::default().fg(Color::White))
        .scroll(scroll.min(max_scroll));

    frame.render_widget(help, area);
}

/// Render tool detail popup (full screen).
fn render_tool_detail_popup(frame: &mut Frame, area: Rect, app: &App) {
    let popup_area = area;

    // Get the selected tool
    if let Some(ref tool_id) = app.selected_tool
        && let Some(display) = app.chat.get_tool(tool_id)
    {
        chat::render_tool_fullscreen(
            frame,
            popup_area,
            display,
            app.tool_detail_scroll,
            app.band_bg,
        );
    }
}

/// Render tier model picker as a popup menu.
fn render_tier_model_picker(frame: &mut Frame, area: Rect, app: &App) {
    use may_config::config::ModelTier;

    let tier_name = match app.tier_picker_tier {
        Some(ModelTier::Advanced) => "Advanced",
        Some(ModelTier::Balanced) => "Balanced",
        Some(ModelTier::Fast) => "Fast",
        Some(ModelTier::ImageGeneration) => "Image Generation",
        None => "Model",
    };

    // Create a popup area (60% width, 50% height, centered)
    let popup_width = (area.width * 60 / 100).clamp(40, 80);
    let popup_height = (area.height * 50 / 100).clamp(10, 20);
    let popup_x = area.x + (area.width.saturating_sub(popup_width)) / 2;
    let popup_y = area.y + (area.height.saturating_sub(popup_height)) / 2;
    let popup_area = Rect::new(popup_x, popup_y, popup_width, popup_height);

    // Clear the popup area, then fill it: the sections draw over the fill.
    frame.render_widget(Clear, popup_area);
    let block = panel(
        Some(Span::raw(format!(" Select {tier_name} Model "))),
        Color::Cyan,
        app.band_bg,
    );
    let inner_area = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    // Layout: Search + List
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Search box
            Constraint::Min(3),    // Model list
        ])
        .split(inner_area);

    // Search box
    let search_display = if app.tier_picker_query.is_empty() {
        "Type to search...".to_string()
    } else {
        app.tier_picker_query.clone()
    };
    let search = Paragraph::new(search_display)
        .block(panel(
            Some(Span::raw(" Search ")),
            Color::DarkGray,
            app.band_bg,
        ))
        .style(if app.tier_picker_query.is_empty() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::White)
        });
    frame.render_widget(search, chunks[0]);
    let caret_x = chunks[0].x
        + 1
        + u16::try_from(UnicodeWidthStr::width(app.tier_picker_query.as_str())).unwrap_or(u16::MAX);
    frame.set_cursor_position((
        caret_x.min(chunks[0].right().saturating_sub(2)),
        chunks[0].y + 1,
    ));

    // Model list or loading indicator
    if app.tier_picker_loading {
        let loading = Paragraph::new("Loading models...")
            .style(Style::default().fg(Color::Yellow))
            .alignment(ratatui::layout::Alignment::Center)
            .block(panel(
                Some(Span::raw(" Models ")),
                Color::DarkGray,
                app.band_bg,
            ));
        frame.render_widget(loading, chunks[1]);
    } else {
        // Show visible window of models (scrolling)
        let visible_height = chunks[1].height.saturating_sub(2) as usize; // -2 for borders
        let total = app.tier_picker_filtered.len();
        let selected = app.tier_picker_selected;

        // Calculate scroll offset to keep selected item visible
        let scroll_offset = if selected >= visible_height {
            selected - visible_height + 1
        } else {
            0
        };

        let items: Vec<ListItem> = app
            .tier_picker_filtered
            .iter()
            .enumerate()
            .skip(scroll_offset)
            .take(visible_height)
            .map(|(display_idx, &model_idx)| {
                let fetched = app.tier_picker_models.get(model_idx);
                let model_id = fetched.map_or("", |m| m.id.as_str());
                let provider_id = fetched.map_or("", |m| m.provider_id.as_str());
                let label = may_providers::models::model_display_name(model_id).unwrap_or(model_id);
                // Check if model matches tier (for visual indicator)
                let info = aither_models::lookup(model_id);
                let tier_match = app
                    .tier_picker_tier
                    .and_then(|tier| {
                        info.map(|i| may_config::config::get_model_tier(i.id()) == tier)
                    })
                    .unwrap_or(false);

                let style = if display_idx == selected {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else if tier_match {
                    Style::default().fg(Color::Green)
                } else if info.is_some() {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let provider_style = if display_idx == selected {
                    Style::default().fg(Color::DarkGray).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let prefix = if display_idx == selected { "> " } else { "  " };
                let mut spans = vec![
                    Span::styled(prefix, style),
                    Span::styled(label.to_string(), style),
                ];
                if !provider_id.is_empty() {
                    spans.push(Span::styled(format!(" [{provider_id}]"), provider_style));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let title = if total > 0 {
            format!(" {tier_name} ({total}) ")
        } else {
            format!(" {tier_name} (no models) ")
        };

        let list = List::new(items).block(panel(Some(Span::raw(title)), Color::Cyan, app.band_bg));
        frame.render_widget(list, chunks[1]);
    }
}

/// Render a picker's search prompt (`"Type to search..."` when empty, or
/// `"Search: <query>"` otherwise) into `area` and place the terminal cursor at
/// the active insertion column.
pub(super) fn render_search_line(frame: &mut Frame, area: Rect, query: &str) {
    const PREFIX: &str = "Search: ";
    let search_line = if query.is_empty() {
        Line::from(Span::styled(
            "Type to search...",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Line::from(vec![
            Span::styled(PREFIX, Style::default().fg(Color::Cyan)),
            Span::styled(query, Style::default().fg(Color::Yellow)),
        ])
    };
    frame.render_widget(Paragraph::new(vec![search_line, Line::from("")]), area);
    let caret_col = if query.is_empty() {
        0
    } else {
        PREFIX.len() + UnicodeWidthStr::width(query)
    };
    let caret_x = area.x + u16::try_from(caret_col).unwrap_or(u16::MAX);
    frame.set_cursor_position((caret_x.min(area.right().saturating_sub(1)), area.y));
}

/// Render a `provider::model` selector as `<display_name_or_id> [provider]`
/// with `[provider]` in `provider_style`.
pub(super) fn model_selector_spans(
    raw: &str,
    primary_style: Style,
    provider_style: Style,
) -> Vec<Span<'static>> {
    let Ok(selector) = raw.parse::<may_protocol::model_selector::ModelSelector>() else {
        return vec![Span::styled(raw.to_string(), primary_style)];
    };
    let label = may_providers::models::model_display_name(selector.model_id())
        .unwrap_or_else(|| selector.model_id());
    vec![
        Span::styled(label.to_string(), primary_style),
        Span::styled(format!(" [{}]", selector.provider_id()), provider_style),
    ]
}

/// Render model select popup (anchored near input area): a search line, the
/// filtered selector list and a hint footer. A catalog refresh in flight is
/// named in the title so the list is never mistaken for final.
fn render_model_select_popup(frame: &mut Frame, area: Rect, app: &App) {
    let popup_area = area;

    let filtered = app.filtered_model_select();
    let filtered_len = filtered.len();
    let label = match app.model_select_purpose {
        crate::app::ModelSelectPurpose::SessionModel => "Select Model",
        crate::app::ModelSelectPurpose::TrumanModel { .. } => "Select Truman Model",
        crate::app::ModelSelectPurpose::FusionSidekick => "Select Fusion Sidekick Model",
    };
    let title = if app.model_select_query.is_empty() {
        format!("{label} ({})", app.model_select_list.len())
    } else {
        format!("{label} ({filtered_len}/{})", app.model_select_list.len())
    };
    let title = if app.model_select_rx.is_some() {
        format!("{title} — fetching…")
    } else {
        title
    };

    let block = panel(Some(Span::raw(title)), Color::Cyan, app.band_bg);
    let inner_area = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Search input
            Constraint::Min(1),    // Model list
            Constraint::Length(2), // Footer hints
        ])
        .split(inner_area);

    render_search_line(frame, chunks[0], &app.model_select_query);

    // Keep the highlighted row inside the visible window as the selection
    // moves past either edge of the sheet.
    let visible_height = chunks[1].height as usize;
    let selected = app.model_select_index;
    let scroll_offset = if selected >= visible_height {
        selected - visible_height + 1
    } else {
        0
    };

    let current_model = app.model_select_current();
    let current_model = current_model.as_deref();
    let provider_style = Style::default().fg(Color::DarkGray);
    let mut items: Vec<ListItem> = filtered
        .iter()
        .enumerate()
        .skip(scroll_offset)
        .take(visible_height.max(1))
        .map(|(display_idx, &(_, model))| {
            let prefix = if display_idx == selected { "> " } else { "  " };
            let current = current_model
                .is_some_and(|m| may_providers::models::same_selectable_model(m, model));
            let style = if display_idx == selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(ratatui::style::Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let mut spans = vec![Span::styled(prefix, style)];
            spans.extend(model_selector_spans(model, style, provider_style));
            if current {
                spans.push(Span::styled(" (current)", style));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    if filtered_len == 0 {
        items.push(ListItem::new(Span::styled(
            "  No matching models.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(List::new(items), chunks[1]);

    let footer_line = if app.model_select_query.is_empty() {
        Line::from(vec![
            Span::styled("[jk] ", Style::default().fg(Color::Cyan)),
            Span::styled("Nav", Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("[Type] ", Style::default().fg(Color::Cyan)),
            Span::styled("Search", Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("[Enter] ", Style::default().fg(Color::Cyan)),
            Span::styled("Select", Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("[Esc] ", Style::default().fg(Color::Cyan)),
            Span::styled("Close", Style::default().fg(Color::White)),
        ])
    } else {
        Line::from(vec![
            Span::styled("[↑↓] ", Style::default().fg(Color::Cyan)),
            Span::styled("Navigate", Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("[Enter] ", Style::default().fg(Color::Cyan)),
            Span::styled("Select", Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("[Esc] ", Style::default().fg(Color::Cyan)),
            Span::styled("Clear search", Style::default().fg(Color::White)),
        ])
    };
    frame.render_widget(Paragraph::new(vec![Line::from(""), footer_line]), chunks[2]);
}

/// Render the rewind picker: the session's user prompts with the file
/// changes the turn each started produced, plus a trailing `(current)`
/// entry. Rewind is conversation-only — landed code is undone through a
/// revert PR, never through the picker.
fn render_rewind_popup(frame: &mut Frame, area: Rect, state: &RewindState, bg: Option<Color>) {
    let popup_area = area;

    let selected_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let normal_style = Style::default().fg(Color::White);
    let mut items: Vec<ListItem> = Vec::with_capacity(state.targets.len() + 1);
    for (idx, target) in state.targets.iter().enumerate() {
        let prefix = if idx == state.selected { "> " } else { "  " };
        let style = if idx == state.selected {
            selected_style
        } else {
            normal_style
        };
        items.push(ListItem::new(vec![
            Line::from(Span::styled(
                format!("{prefix}{}", prompt_preview(&target.content)),
                style,
            )),
            Line::from(Span::styled(
                format!(
                    "    ± {} files (+{} −{})",
                    target.files, target.additions, target.deletions
                ),
                Style::default().fg(Color::DarkGray),
            )),
        ]));
    }
    items.push(ListItem::new(Line::from(Span::styled(
        if state.selected == state.targets.len() {
            "> (current)"
        } else {
            "  (current)"
        },
        if state.selected == state.targets.len() {
            selected_style
        } else {
            Style::default().fg(Color::DarkGray)
        },
    ))));

    let list = List::new(items).block(panel(
        Some(Span::raw("Rewind to before… (Enter select, Esc cancel)")),
        Color::Cyan,
        bg,
    ));
    frame.render_widget(list, popup_area);
}

/// First line of a prompt, truncated to one display row.
fn prompt_preview(content: &str) -> String {
    const MAX_CHARS: usize = 72;
    let first = content.lines().next().unwrap_or_default().trim();
    if UnicodeWidthStr::width(first) > MAX_CHARS {
        let mut preview = crate::grapheme::prefix_within_width(first, MAX_CHARS - 1).to_string();
        preview.push('…');
        preview
    } else {
        first.to_string()
    }
}

/// Second line of a job row. Only a running job shows how long it has been
/// going: the registry records no end time, so a finished job's time since
/// start would keep growing for as long as the row is on screen.
fn job_row_detail(job: &aither_sandbox::JobInfo, status: &str) -> String {
    if matches!(job.status, aither_sandbox::JobStatus::Running) {
        format!(
            "    {status} · {} · pid {}",
            chat::format_elapsed(job.started_at.elapsed().as_secs()),
            job.pid
        )
    } else {
        format!("    {status} · pid {}", job.pid)
    }
}

/// Jobs panel: bottom-anchored drawer listing running subagents and
/// background terminal jobs.
fn render_bots_panel(
    frame: &mut Frame,
    area: Rect,
    state: &crate::state::BotsState,
    band_bg: Option<Color>,
) {
    let title = state.current().map_or_else(
        || " May Bots · n: create bot · r: refresh · Esc: close ".to_string(),
        |bot| {
            format!(
                " May Bots — {} ({}) [{}] · Tab: switch tab · n: new · i: message · a/d: approval · r: refresh · Esc: close ",
                bot.name,
                bot.agent_id,
                state.tab.label()
            )
        },
    );
    let mut style = Style::default();
    if let Some(bg) = band_bg {
        style = style.bg(bg);
    }
    let block = Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .title(title)
        .style(style);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(notice) = &state.notice {
        lines.push(Line::styled(
            format!("Notice: {notice}"),
            Style::default().fg(Color::Yellow),
        ));
    }
    if state.creating_bot {
        lines.push(Line::styled(
            format!("New bot name> {}_", state.input),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    } else if state.composing {
        lines.push(Line::styled(
            format!("Send message> {}_", state.input),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if state.loading && state.bots.is_empty() {
        lines.push(Line::from("Loading resident bots..."));
    } else if state.bots.is_empty() {
        lines.push(Line::from(
            "No resident May Bots yet. Press `n` to create one.",
        ));
    } else {
        for (idx, bot) in state.bots.iter().enumerate() {
            let prefix = if idx == state.selected { "> " } else { "  " };
            let row_style = if idx == state.selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            lines.push(Line::styled(
                format!(
                    "{prefix}{} ({}) [{}] inbox:{} approvals:{}",
                    bot.name, bot.agent_id, bot.run_state, bot.pending_inbox, bot.pending_approvals
                ),
                row_style,
            ));
        }
        lines.push(Line::from("─".repeat(usize::from(inner.width.min(80)))));

        match state.tab {
            crate::state::BotsTab::Chat => {
                if state.messages.is_empty() {
                    lines.push(Line::from("No chat messages yet. Press `i` to message."));
                } else {
                    for msg in state.messages.iter().rev().take(12).rev() {
                        lines.push(Line::from(format!(
                            "[{}] {}: {}",
                            msg.ts_utc, msg.role, msg.content
                        )));
                    }
                }
            }
            crate::state::BotsTab::Trace => {
                if state.trace.is_empty() {
                    lines.push(Line::from("No internal trace entries yet."));
                } else {
                    for entry in state.trace.iter().rev().take(12).rev() {
                        lines.push(Line::from(format!(
                            "[{}] ({}) {}",
                            entry.ts_utc, entry.kind, entry.content
                        )));
                    }
                }
            }
            crate::state::BotsTab::Approvals => {
                if state.approvals.is_empty() {
                    lines.push(Line::from("No approval requests."));
                } else {
                    for (idx, item) in state.approvals.iter().enumerate() {
                        let sel = if idx == state.approval_selected {
                            "> "
                        } else {
                            "  "
                        };
                        let note = item
                            .decision_note
                            .as_deref()
                            .map_or_default(|n| format!(" | note: {n}"));
                        lines.push(Line::from(format!(
                            "{sel}[{}] {} {} ({}) {}{}",
                            item.status,
                            item.gate,
                            item.requester_id,
                            item.request_id,
                            item.subject,
                            note
                        )));
                    }
                }
            }
            crate::state::BotsTab::Memory => {
                lines.push(Line::styled(
                    "Memory tree:",
                    Style::default().add_modifier(Modifier::BOLD),
                ));
                if let Some(root) = &state.memory_tree {
                    let mut stack: Vec<(usize, &may_protocol::bot::BotMemoryNode)> =
                        vec![(0, root)];
                    let mut shown = 0usize;
                    while let Some((depth, node)) = stack.pop() {
                        if shown >= 12 {
                            break;
                        }
                        if !node.path.is_empty() {
                            let indent = "  ".repeat(depth);
                            lines.push(Line::from(format!("{indent}- {}", node.path)));
                            shown += 1;
                        }
                        for child in node.children.iter().rev() {
                            stack.push((depth + 1, child));
                        }
                    }
                }
                lines.push(Line::styled(
                    "Recent memory.git commits:",
                    Style::default().add_modifier(Modifier::BOLD),
                ));
                for commit in state.memory_commits.iter().take(8) {
                    let short: String = commit.sha.chars().take(8).collect();
                    lines.push(Line::from(format!("  {short} {}", commit.subject)));
                }
            }
        }
    }

    frame.render_widget(
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
        inner,
    );
}

fn render_jobs_panel(frame: &mut Frame, area: Rect, app: &App) {
    use crate::reducer::{JobRow, jobs_rows};

    let rows = jobs_rows(app);
    let panel_area = area;

    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let prefix = if idx == app.jobs_selected { "> " } else { "  " };
            let selected = idx == app.jobs_selected;
            let title_style = if selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let (title, detail) = match row {
                JobRow::Subagent(run) => {
                    let preview: String = run
                        .prompt
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(48)
                        .collect();
                    (
                        vec![Span::styled(
                            format!("{prefix}◉ subagent {}", run.agent),
                            title_style,
                        )],
                        format!(
                            "    {} · {} tok (in {}, out {}) · {}",
                            chat::format_elapsed(run.elapsed_secs()),
                            chat::format_number(
                                usize::try_from(run.total_tokens()).unwrap_or(usize::MAX)
                            ),
                            chat::format_number(
                                usize::try_from(run.prompt_tokens).unwrap_or(usize::MAX)
                            ),
                            chat::format_number(
                                usize::try_from(run.completion_tokens).unwrap_or(usize::MAX)
                            ),
                            preview,
                        ),
                    )
                }
                JobRow::Job(job) => {
                    let (icon, status) = match &job.status {
                        aither_sandbox::JobStatus::Running => ("●", "running".to_string()),
                        aither_sandbox::JobStatus::Completed { exit_code, .. } => {
                            ("✓", format!("exit {exit_code}"))
                        }
                        aither_sandbox::JobStatus::Failed { error, .. } => {
                            ("✗", format!("failed: {error}"))
                        }
                        aither_sandbox::JobStatus::Killed { .. } => ("■", "killed".to_string()),
                    };
                    let first_line = job.script.lines().next().unwrap_or("");
                    let cmd: String = first_line.chars().take(60).collect();
                    let mut title = vec![Span::styled(
                        format!("{prefix}{icon} pid {} · ", job.pid),
                        title_style,
                    )];
                    title.extend(
                        app.chat
                            .assets()
                            .highlighting
                            .spans(chat::interpreter_syntax(job.interpreter), &cmd)
                            .into_iter()
                            .next()
                            .unwrap_or_default(),
                    );
                    (title, job_row_detail(job, &status))
                }
            };
            ListItem::new(vec![
                Line::from(title),
                Line::from(Span::styled(detail, Style::default().fg(Color::DarkGray))),
            ])
        })
        .collect();

    let title = if rows.is_empty() {
        "Jobs & subagents — none running (Esc close)"
    } else {
        "Jobs & subagents (↑↓ select · Enter open · x stop · r refresh · Esc close)"
    };
    let list = List::new(items).block(panel(Some(Span::raw(title)), Color::Cyan, app.band_bg));
    frame.render_widget(list, panel_area);
}

/// Job/subagent detail: bottom drawer with live stats or buffered output.
fn render_job_detail(
    frame: &mut Frame,
    area: Rect,
    state: &JobDetailState,
    highlighting: &super::highlight::Highlighting,
    bg: Option<Color>,
) {
    let (title, body): (Vec<Span<'_>>, Vec<Line<'_>>) = match state.target {
        JobDetailTarget::Job(pid) => {
            let title = state.job.as_ref().map_or_else(
                || vec![Span::raw(format!("job {pid} — gone"))],
                |job| {
                    let status = match &job.status {
                        aither_sandbox::JobStatus::Running => format!(
                            "running · {}",
                            chat::format_elapsed(job.started_at.elapsed().as_secs())
                        ),
                        aither_sandbox::JobStatus::Completed { exit_code, .. } => {
                            format!("exit {exit_code}")
                        }
                        aither_sandbox::JobStatus::Failed { error, .. } => {
                            format!("failed: {error}")
                        }
                        aither_sandbox::JobStatus::Killed { .. } => "killed".to_string(),
                    };
                    let cmd: String = job
                        .script
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(48)
                        .collect();
                    let mut spans = vec![Span::raw(format!("job {} · ", job.pid))];
                    spans.extend(
                        highlighting
                            .spans(chat::interpreter_syntax(job.interpreter), &cmd)
                            .into_iter()
                            .next()
                            .unwrap_or_default(),
                    );
                    spans.push(Span::raw(format!(" — {status}")));
                    spans
                },
            );
            let mut lines: Vec<Line<'_>> = Vec::new();
            if let Some(output) = &state.output {
                lines.extend(
                    String::from_utf8_lossy(output)
                        .lines()
                        .map(|line| Line::from(line.to_string())),
                );
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no buffered output)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            (title, lines)
        }
        JobDetailTarget::Subagent(_) => state.subagent.as_ref().map_or_else(
            || {
                (
                    vec![Span::raw("subagent — gone")],
                    vec![Line::from(Span::styled(
                        "(finished)",
                        Style::default().fg(Color::DarkGray),
                    ))],
                )
            },
            |run| {
                let status = if state.finished {
                    "finished"
                } else {
                    "running"
                };
                let title = format!(
                    "subagent {} — {status} · {} · {} tok (in {}, out {}) · {} req",
                    run.agent,
                    chat::format_elapsed(run.elapsed_secs()),
                    chat::format_number(usize::try_from(run.total_tokens()).unwrap_or(usize::MAX)),
                    chat::format_number(usize::try_from(run.prompt_tokens).unwrap_or(usize::MAX)),
                    chat::format_number(
                        usize::try_from(run.completion_tokens).unwrap_or(usize::MAX)
                    ),
                    run.requests,
                );
                let mut lines = vec![Line::from(Span::styled(
                    "prompt:",
                    Style::default().fg(Color::DarkGray),
                ))];
                lines.extend(run.prompt.lines().map(|line| Line::from(line.to_string())));
                (vec![Span::raw(title)], lines)
            },
        ),
    };

    let panel_area = area;
    let inner_height = usize::from(panel_area.height.saturating_sub(2));
    let scroll = state.scroll.min(body.len().saturating_sub(inner_height));
    let scroll = u16::try_from(scroll).unwrap_or(u16::MAX);

    let mut title_spans = title;
    title_spans.push(Span::raw(" (Esc back · ↑↓ scroll · x stop · r refresh)"));
    let block = panel(Some(Line::from(title_spans)), Color::Cyan, bg);
    frame.render_widget(
        Paragraph::new(body).block(block).scroll((scroll, 0)),
        panel_area,
    );
}

fn render_btw_popup(frame: &mut Frame, area: Rect, state: &BtwState, bg: Option<Color>) {
    let awaiting_question = !state.loading && !state.done;
    let popup_area = area;

    let title = if awaiting_question {
        "btw — side question (not in history)"
    } else {
        "btw — side question"
    };
    let block = panel(Some(Span::raw(title)), Color::Cyan, bg);
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let mut lines: Vec<Line> = Vec::new();
    if awaiting_question {
        lines.push(Line::from(Span::styled(
            format!("> {}", state.input),
            Style::default().fg(Color::White),
        )));
        // IME anchor at the caret; approximate the wrap for long input.
        let offset = 2 + UnicodeWidthStr::width(state.input.as_str());
        let row_w = usize::from(inner.width).max(1);
        let caret_row = usize::from(inner.y)
            .saturating_add(offset / row_w)
            .min(usize::from(inner.bottom()).saturating_sub(1));
        let caret_col = usize::from(inner.x) + offset % row_w;
        frame.set_cursor_position((
            u16::try_from(caret_col).unwrap_or(u16::MAX),
            u16::try_from(caret_row).unwrap_or(u16::MAX),
        ));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Ask a quick question about this session — Enter ask · Esc close",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!("> {}", state.input),
            Style::default().fg(Color::Yellow),
        )));
        lines.push(Line::from(""));
        if state.answer.is_empty() && state.loading {
            lines.push(Line::from(Span::styled(
                "thinking…",
                Style::default().fg(Color::DarkGray),
            )));
        }
        for line in state.answer.lines() {
            lines.push(Line::from(Span::styled(
                line.to_string(),
                Style::default().fg(Color::White),
            )));
        }
        if state.loading {
            lines.push(Line::from(Span::styled(
                "▌",
                Style::default().fg(Color::White),
            )));
        }
        if let Some(error) = &state.error {
            lines.push(Line::from(Span::styled(
                format!("error: {error}"),
                Style::default().fg(Color::Red),
            )));
        }
        if state.done {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Esc/q close · ↑↓ scroll",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    let paragraph = WrappedParagraph::new(lines).scroll(state.scroll);
    frame.render_widget(paragraph, inner);
}

/// The report's groups in display order, with the heading of each.
fn progress_groups(
    report: &may_protocol::progress::ProgressReport,
) -> [(&'static str, &[String]); 4] {
    [
        ("Waiting to land", &report.waiting_to_land),
        ("Waiting on something else", &report.waiting_on_other),
        ("Not started", &report.not_started),
        ("Waiting on you", &report.waiting_on_user),
    ]
}

fn render_progress_popup(frame: &mut Frame, area: Rect, state: &ProgressState, bg: Option<Color>) {
    let block = panel(
        Some(Span::raw("progress (not in history)")),
        Color::Cyan,
        bg,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [bar_area, body_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

    let mut lines: Vec<Line> = Vec::new();
    if let Some(report) = &state.report {
        let ratio = if report.total == 0 {
            0.0
        } else {
            f64::from(report.done) / f64::from(report.total)
        };
        frame.render_widget(
            LineGauge::default()
                .label(format!("{}/{}", report.done, report.total))
                .ratio(ratio)
                .filled_style(Style::default().fg(Color::Green))
                .unfilled_style(Style::default().fg(Color::DarkGray)),
            bar_area,
        );
        for (heading, items) in progress_groups(report) {
            if items.is_empty() {
                continue;
            }
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                heading,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.extend(items.iter().map(|item| {
                Line::from(Span::styled(
                    format!("• {item}"),
                    Style::default().fg(Color::White),
                ))
            }));
        }
    } else if state.loading {
        lines.push(Line::from(Span::styled(
            "thinking…",
            Style::default().fg(Color::DarkGray),
        )));
    }
    if let Some(error) = &state.error {
        lines.push(Line::from(Span::styled(
            format!("error: {error}"),
            Style::default().fg(Color::Red),
        )));
    }
    if !state.loading {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Esc/q close · ↑↓ scroll",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(WrappedParagraph::new(lines).scroll(state.scroll), body_area);
}

/// Helper to create a centered rect.
pub(super) fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

/// Render Copilot OAuth authentication screen.
fn render_copilot_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    // Center the content
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Min(12),
            Constraint::Percentage(25),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(15),
            Constraint::Min(50),
            Constraint::Percentage(15),
        ])
        .split(chunks[1]);

    let content = match &app.copilot_auth_status {
        Some(CopilotAuthStatus::RequestingCode) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Requesting authorization code...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
            ]
        }
        Some(CopilotAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Open your browser and visit:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {verification_uri}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. Enter the code:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {user_code}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Waiting for authorization...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: open browser & copy code | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(CopilotAuthStatus::Success) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication successful!",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to continue]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(CopilotAuthStatus::Failed(error)) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication failed:",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("  {error}"),
                    Style::default().fg(Color::Red),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to go back]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        None => {
            vec![Line::from("")]
        }
    };

    let widget = Paragraph::new(content)
        .block(
            panel(
                Some(Span::raw(" GitHub Copilot Authentication ")),
                Color::Magenta,
                app.band_bg,
            )
            .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

fn render_chatgpt_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(20),
            Constraint::Min(14),
            Constraint::Percentage(20),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(10),
            Constraint::Min(60),
            Constraint::Percentage(10),
        ])
        .split(chunks[1]);

    let content = match &app.chatgpt_auth_status {
        Some(ChatgptAuthStatus::Working) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Contacting OpenAI...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
            ]
        }
        Some(ChatgptAuthStatus::WaitingForCallback { url }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Open this URL in your browser and authorize:",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!("   {url}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. The browser will redirect to localhost:1455 automatically.",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Waiting for authorization callback...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: open browser | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(ChatgptAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Open your browser and visit:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {verification_uri}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. Enter the code:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {user_code}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Waiting for authorization...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: open browser & copy code | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(ChatgptAuthStatus::Success) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication successful!",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to continue]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(ChatgptAuthStatus::Failed(error)) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication failed:",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("  {error}"),
                    Style::default().fg(Color::Red),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to go back]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        None => {
            vec![Line::from("")]
        }
    };

    let widget = Paragraph::new(content)
        .block(
            panel(
                Some(Span::raw(" ChatGPT Authentication ")),
                Color::Magenta,
                app.band_bg,
            )
            .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

/// Render the `/login` provider picker.
fn render_forge_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    use crate::state::ForgeAuthStep as Step;

    let mut content = vec![Line::from("")];
    match app.forge_auth.as_ref() {
        Some(Step::PickMode {
            host,
            selected,
            configured,
        }) => {
            content.push(Line::from(format!(" Sign in to {host}")));
            content.push(Line::from(""));
            let mut entries = vec![
                "Personal access token",
                "OAuth device flow",
                "The host's own CLI login",
            ];
            if *configured {
                entries.push("Disconnect");
            }
            for (index, name) in entries.iter().enumerate() {
                let on = index == *selected;
                content.push(Line::from(vec![
                    Span::styled(
                        if on { " › " } else { "   " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        *name,
                        Style::default().fg(if on { Color::Cyan } else { Color::White }),
                    ),
                ]));
            }
        }
        Some(Step::Host { input }) => {
            content.push(Line::from(" Forge host (host[:port]):"));
            content.push(Line::from(format!("  {input}")));
        }
        Some(Step::Token { host, input }) => {
            content.push(Line::from(format!(" Personal access token for {host}:")));
            content.push(Line::from(format!("  {}", "*".repeat(input.len()))));
        }
        Some(Step::ClientId { host, input }) => {
            content.push(Line::from(format!(" OAuth client_id for {host}:")));
            content.push(Line::from(format!("  {input}")));
        }
        Some(Step::Device {
            host,
            user_code,
            verification_uri,
            status,
            ..
        }) => {
            content.push(Line::from(format!(" Approve {host} at:")));
            content.push(Line::from(format!("  {verification_uri}")));
            content.push(Line::from(""));
            content.push(Line::from(format!("  Code: {user_code}")));
            content.push(Line::from(format!("  {status}")));
        }
        None => content.push(Line::from(" Forge login")),
    }
    let sheet = Paragraph::new(content)
        .block(
            Block::default()
                .title(" Forge login ")
                .borders(ratatui::widgets::Borders::ALL),
        )
        .wrap(ratatui::widgets::Wrap { trim: false });
    frame.render_widget(sheet, area);
}

fn render_login_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Min(12),
            Constraint::Percentage(25),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(15),
            Constraint::Min(60),
            Constraint::Percentage(15),
        ])
        .split(chunks[1]);

    let mut content = vec![Line::from("")];
    for (index, provider) in LOGIN_PROVIDERS.iter().enumerate() {
        let selected = index == app.login_selected;
        let mut spans = vec![
            Span::styled(
                if selected { " › " } else { "   " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                provider.name,
                Style::default().fg(if selected { Color::Cyan } else { Color::White }),
            ),
            Span::styled(
                format!(" — {}", provider.detail),
                Style::default().fg(Color::DarkGray),
            ),
        ];
        if app.login_signed_in(provider.id) {
            spans.push(Span::styled(
                "  signed in",
                Style::default().fg(Color::Green),
            ));
        }
        content.push(Line::from(spans));
    }
    content.push(Line::from(""));
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        "[Enter: sign in | Esc: close]",
        Style::default().fg(Color::DarkGray),
    )));

    let widget = Paragraph::new(content)
        .block(
            panel(
                Some(Span::raw(" Sign in to a provider ")),
                Color::Magenta,
                app.band_bg,
            )
            .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

/// Render the Quotio local connection flow.
fn render_quotio_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    fn step_line(
        lines: &mut Vec<Line<'static>>,
        step: QuotioAuthStep,
        current: QuotioAuthStep,
        label: &str,
    ) {
        let done = step_rank(step) < step_rank(current);
        let active = step == current;
        let (marker, color) = if done {
            (" ✓ ", Color::Green)
        } else if active {
            (" … ", Color::Yellow)
        } else {
            ("   ", Color::DarkGray)
        };
        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(color)),
            Span::styled(
                label.to_string(),
                Style::default().fg(if active {
                    Color::White
                } else {
                    Color::DarkGray
                }),
            ),
        ]));
    }

    const fn step_rank(step: QuotioAuthStep) -> u8 {
        match step {
            QuotioAuthStep::CheckingApp => 0,
            QuotioAuthStep::VerifyingHelper => 1,
            QuotioAuthStep::CheckingSchema => 2,
            QuotioAuthStep::ImportingKey => 3,
            QuotioAuthStep::CheckingModels => 4,
        }
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(20),
            Constraint::Min(16),
            Constraint::Percentage(20),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(12),
            Constraint::Min(64),
            Constraint::Percentage(12),
        ])
        .split(chunks[1]);

    let mut content = vec![Line::from("")];
    match &app.quotio_auth_status {
        Some(QuotioAuthStatus::Working { step }) => {
            let current = *step;
            step_line(
                &mut content,
                QuotioAuthStep::CheckingApp,
                current,
                "Check Quotio.app and its bundled quotio-cli helper",
            );
            step_line(
                &mut content,
                QuotioAuthStep::VerifyingHelper,
                current,
                "Verify the official Quotio helper signature",
            );
            step_line(
                &mut content,
                QuotioAuthStep::CheckingSchema,
                current,
                "Check schema-2 quota support offline",
            );
            step_line(
                &mut content,
                QuotioAuthStep::ImportingKey,
                current,
                "Import a CLIProxyAPI client key",
            );
            step_line(
                &mut content,
                QuotioAuthStep::CheckingModels,
                current,
                "Validate the key and read visible models",
            );
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                "The helper stays inside Quotio.app; it is never added to PATH.",
                Style::default().fg(Color::DarkGray),
            )));
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                "[Esc: cancel]",
                Style::default().fg(Color::DarkGray),
            )));
        }
        Some(QuotioAuthStatus::Success {
            version,
            app_version,
            model_count,
        }) => {
            content.push(Line::from(Span::styled(
                "Quotio connected",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            )));
            content.push(Line::from(""));
            content.push(Line::from(format!("Helper: {version}")));
            if let Some(app_version) = app_version {
                content.push(Line::from(format!("Quotio.app: {app_version}")));
            }
            content.push(Line::from(format!(
                "Models visible through the local proxy: {model_count}"
            )));
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                "The quotio provider is configured for inference; /usage can now include account quota.",
                Style::default().fg(Color::DarkGray),
            )));
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                "[Press Enter to continue]",
                Style::default().fg(Color::DarkGray),
            )));
        }
        Some(QuotioAuthStatus::Failed { step, message }) => {
            let step_name = match step {
                QuotioAuthStep::CheckingApp => "checking Quotio.app",
                QuotioAuthStep::VerifyingHelper => "verifying the helper",
                QuotioAuthStep::CheckingSchema => "checking schema-2 support",
                QuotioAuthStep::ImportingKey => "importing the proxy key",
                QuotioAuthStep::CheckingModels => "checking visible models",
            };
            content.push(Line::from(Span::styled(
                format!("Quotio connection failed while {step_name}"),
                Style::default()
                    .fg(Color::Red)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            )));
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(Color::Red),
            )));
            content.push(Line::from(""));
            content.push(Line::from(Span::styled(
                "[Press Enter to go back]",
                Style::default().fg(Color::DarkGray),
            )));
        }
        None => {}
    }

    let widget = Paragraph::new(content)
        .block(
            panel(Some(Span::raw(" Quotio ")), Color::Magenta, app.band_bg)
                .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

/// Render xAI Grok OAuth authentication screen.
fn render_grok_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Min(12),
            Constraint::Percentage(25),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(15),
            Constraint::Min(50),
            Constraint::Percentage(15),
        ])
        .split(chunks[1]);

    let content = match &app.grok_auth_status {
        Some(GrokAuthStatus::RequestingCode) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Requesting authorization code...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
            ]
        }
        Some(GrokAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Sign in with your xAI account at:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {verification_uri}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. Enter the code:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {user_code}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Waiting for authorization...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: open browser & copy code | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(GrokAuthStatus::Success) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication successful!",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to continue]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(GrokAuthStatus::Failed(error)) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication failed:",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("  {error}"),
                    Style::default().fg(Color::Red),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to go back]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        None => {
            vec![Line::from("")]
        }
    };

    let widget = Paragraph::new(content)
        .block(
            panel(
                Some(Span::raw(" xAI Grok Authentication ")),
                Color::Magenta,
                app.band_bg,
            )
            .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

/// Render `OpenRouter` OAuth authentication screen.
fn render_openrouter_auth_screen(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(20),
            Constraint::Min(14),
            Constraint::Percentage(20),
        ])
        .split(area);

    let center_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(10),
            Constraint::Min(60),
            Constraint::Percentage(10),
        ])
        .split(chunks[1]);

    let content = match &app.openrouter_auth_status {
        Some(OpenrouterAuthStatus::Working) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Preparing sign-in...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
            ]
        }
        Some(OpenrouterAuthStatus::WaitingForCallback { url }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Open this URL in your browser and authorize:",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!("   {url}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. The browser will redirect to localhost:54549 automatically.",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Waiting for authorization callback...",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: open browser | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(OpenrouterAuthStatus::ManualEntry { url, input }) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "1. Open this URL in a browser and authorize:",
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    format!("   {url}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "2. Paste the redirect URL, the code, or an sk-or- API key:",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!("   > {input}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter: submit | Esc: cancel]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(OpenrouterAuthStatus::Success) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication successful!",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to continue]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        Some(OpenrouterAuthStatus::Failed(error)) => {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Authentication failed:",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("  {error}"),
                    Style::default().fg(Color::Red),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Press Enter to go back]",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        }
        None => {
            vec![Line::from("")]
        }
    };

    let widget = Paragraph::new(content)
        .block(
            panel(
                Some(Span::raw(" OpenRouter Sign-in ")),
                Color::Magenta,
                app.band_bg,
            )
            .title_alignment(ratatui::layout::Alignment::Center),
        )
        .alignment(ratatui::layout::Alignment::Left);

    frame.render_widget(widget, center_chunks[1]);
}

/// Render the workspace access confirmation as a bottom sheet.
fn render_workspace_confirm(
    frame: &mut Frame,
    area: Rect,
    path: &str,
    reason: &str,
    bg: Option<Color>,
) {
    let content = vec![
        Line::from(Span::styled(
            "The agent is requesting access to:",
            Style::default().fg(Color::White),
        )),
        Line::from(Span::styled(
            format!("  {path}"),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled("Reason:", Style::default().fg(Color::White))),
        Line::from(Span::styled(
            format!("  {reason}"),
            Style::default().fg(Color::Yellow),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("[Y/Enter] ", Style::default().fg(Color::Green)),
            Span::styled("Approve", Style::default().fg(Color::White)),
            Span::raw("    "),
            Span::styled("[N/Esc] ", Style::default().fg(Color::Red)),
            Span::styled("Deny", Style::default().fg(Color::White)),
        ]),
    ];

    let widget = WrappedParagraph::new(content).block(panel(
        Some(Span::raw(" Workspace Access Request ")),
        Color::Yellow,
        bg,
    ));

    frame.render_widget(widget, area);
}

/// The `/permission` sheet's content — label, path, question, option list,
/// hint — for the workspace grant and the repository trust alike. Esc
/// cancels the sheet: the decision in force stays.
fn gate_lines(mode: &AppMode) -> Option<Vec<Line<'static>>> {
    let (label, path, question, description, options, selected) = match mode {
        AppMode::LaunchGrant(state) => (
            "Accessing workspace:",
            state.path.display().to_string(),
            "Do you trust the contents of this project?".to_string(),
            " requires permission to read, edit, and execute files here.".to_string(),
            vec![
                "Yes, I trust this folder".to_string(),
                "No, keep it read-only".to_string(),
            ],
            state.selected,
        ),
        AppMode::RepoTrust(state) => {
            let question = &state.ask.questions[state.ask.current_question];
            (
                "Accessing repository:",
                state.worktree.display().to_string(),
                question.question.clone(),
                " works in an isolated clone; the choice is remembered.".to_string(),
                question.option.clone(),
                state.ask.question_states[state.ask.current_question].cursor,
            )
        }
        _ => return None,
    };
    let mut lines = vec![
        Line::from(Span::styled(
            label,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(path, Style::default().fg(Color::White))),
        Line::from(""),
        Line::from(Span::styled(question, Style::default().fg(Color::White))),
        Line::from(""),
        Line::from(vec![
            Span::styled("May", Style::default().fg(Color::Cyan)),
            Span::styled(description, Style::default().fg(Color::White)),
        ]),
        Line::from(""),
    ];
    for (index, option) in options.iter().enumerate() {
        let (prefix, style) = if index == selected {
            ("> ", Style::default().fg(Color::White))
        } else {
            ("  ", Style::default().fg(Color::DarkGray))
        };
        lines.push(Line::from(Span::styled(format!("{prefix}{option}"), style)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("↑/↓ Navigate · ", Style::default().fg(Color::DarkGray)),
        Span::styled("enter", Style::default().fg(Color::Cyan)),
        Span::styled(" Confirm · ", Style::default().fg(Color::DarkGray)),
        Span::styled("esc", Style::default().fg(Color::Cyan)),
        Span::styled(" Cancel", Style::default().fg(Color::DarkGray)),
    ]));
    Some(lines)
}

/// Rows the `/permission` sheet takes: its content lines plus the border.
fn gate_sheet_rows(mode: &AppMode) -> usize {
    gate_lines(mode).map_or(3, |lines| lines.len() + 2)
}

/// The `/permission` decision as a bottom sheet over the running session.
fn render_gate_sheet(frame: &mut Frame, area: Rect, mode: &AppMode, bg: Option<Color>) {
    let Some(lines) = gate_lines(mode) else {
        return;
    };
    let title = match mode {
        AppMode::LaunchGrant(_) => " Workspace Access ",
        _ => " Repository Trust ",
    };
    frame.render_widget(
        Paragraph::new(lines).block(panel(Some(Span::raw(title)), Color::Yellow, bg)),
        area,
    );
}

/// Render the quit confirmation for a session whose agent still runs.
fn render_quit_confirm(frame: &mut Frame, area: Rect, bg: Option<Color>) {
    let content = vec![
        Line::from(Span::styled(
            "The agent is still running in this session.",
            Style::default().fg(Color::White),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("[Enter/L] ", Style::default().fg(Color::Green)),
            Span::styled(
                "Keep it running in the background",
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled("[S] ", Style::default().fg(Color::Green)),
            Span::styled(
                "Stop the agent, then quit",
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("[Esc] ", Style::default().fg(Color::Red)),
            Span::styled("Cancel", Style::default().fg(Color::White)),
        ]),
    ];

    let widget =
        WrappedParagraph::new(content).block(panel(Some(Span::raw(" Quit ")), Color::Yellow, bg));

    frame.render_widget(widget, area);
}

fn render_permission_confirm(
    frame: &mut Frame,
    area: Rect,
    state: &crate::state::PermissionConfirmState,
    highlighting: &super::highlight::Highlighting,
    tilde_root: Option<&std::path::Path>,
    bg: Option<Color>,
) {
    let mut content = vec![
        Line::from(Span::styled(
            "The agent is requesting elevated terminal access:",
            Style::default().fg(Color::White),
        )),
        Line::from(Span::styled(
            format!("  mode: {}", state.request.mode.as_str()),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
    ];
    if let Some(description) = state
        .request
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        content.push(Line::from(Span::styled(
            format!("  reason: {description}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(ratatui::style::Modifier::BOLD),
        )));
    }
    content.push(Line::from(""));
    if let Some(reading) = state.shown_reading() {
        content.push(Line::from(Span::styled(
            "It will:",
            Style::default().fg(Color::White),
        )));
        content.extend(chat::reading_lines(
            reading,
            Style::default(),
            highlighting,
            tilde_root,
        ));
    } else {
        if !state.show_script
            && let Some(summary) = state
                .request
                .reading
                .as_ref()
                .and_then(|reading| reading.summary())
        {
            content.push(Line::from(Span::styled(
                format!("  {}", summary.line),
                Style::default().fg(Color::Cyan),
            )));
        }
        content.push(Line::from(Span::styled(
            "Script:",
            Style::default().fg(Color::White),
        )));
        let language = chat::interpreter_syntax(
            state
                .request
                .interpreter
                .unwrap_or(aither_sandbox::Interpreter::Shell),
        );
        for spans in highlighting.spans(language, state.request.script.as_str()) {
            let mut line_spans = vec![Span::raw("  ")];
            line_spans.extend(spans);
            content.push(Line::from(line_spans));
        }
    }
    content.push(Line::from(""));
    let mut keys = vec![
        Span::styled("[Y/Enter] ", Style::default().fg(Color::Green)),
        Span::styled("Approve", Style::default().fg(Color::White)),
        Span::raw("    "),
        Span::styled("[N/Esc] ", Style::default().fg(Color::Red)),
        Span::styled("Deny", Style::default().fg(Color::White)),
    ];
    if state
        .request
        .reading
        .as_ref()
        .is_some_and(|reading| reading.pure_edit_files().is_some())
    {
        keys.push(Span::raw("    "));
        keys.push(Span::styled("[S] ", Style::default().fg(Color::Yellow)));
        keys.push(Span::styled(
            if state.show_script {
                "Diff"
            } else {
                "Raw script"
            },
            Style::default().fg(Color::White),
        ));
    }
    content.push(Line::from(keys));

    let widget = WrappedParagraph::new(content).block(panel(
        Some(Span::raw(" Permission Request ")),
        Color::LightRed,
        bg,
    ));
    frame.render_widget(widget, area);
}

/// Blocked rows an `AskUser` sheet lists before it sums up the rest.
const BLOCKED_LISTED: usize = 3;

/// The titles of the `tasks.md` rows marked `BLOCKING <request_id>`, as the
/// sidebar last loaded them.
fn blocked_titles<'a>(app: &'a App, request_id: &str) -> Vec<&'a str> {
    app.sidebar
        .tasks
        .iter()
        .flatten()
        .filter(|row| row.blocking.as_deref() == Some(request_id))
        .map(|row| row.title.as_str())
        .collect()
}

/// Rows the blocked-row list of an `AskUser` sheet takes.
fn blocked_rows(blocked: &[&str]) -> u16 {
    let shown = blocked.len().min(BLOCKED_LISTED) + usize::from(blocked.len() > BLOCKED_LISTED);
    u16::try_from(shown).unwrap_or(u16::MAX)
}

/// Draws the rows an open question blocks at the foot of `inner` and returns
/// the area left above them.
fn render_blocked(frame: &mut Frame, inner: Rect, blocked: &[&str]) -> Rect {
    let height = blocked_rows(blocked).min(inner.height);
    if height == 0 {
        return inner;
    }
    let mut lines: Vec<Line> = blocked
        .iter()
        .take(BLOCKED_LISTED)
        .map(|title| {
            Line::from(vec![
                Span::styled("BLOCKS ", Style::default().fg(Color::Yellow)),
                Span::styled(*title, Style::default().fg(Color::White)),
            ])
        })
        .collect();
    if blocked.len() > BLOCKED_LISTED {
        lines.push(Line::from(Span::styled(
            format!("BLOCKS +{} more", blocked.len() - BLOCKED_LISTED),
            Style::default().fg(Color::Yellow),
        )));
    }
    let body = Rect {
        height: inner.height - height,
        ..inner
    };
    let footer = Rect {
        y: inner.y + body.height,
        height,
        ..inner
    };
    frame.render_widget(Paragraph::new(lines), footer);
    body
}

/// Rows the question text of the `AskUser` sheet takes at `width`.
fn ask_question_rows(question: &str, width: u16) -> u16 {
    let inner = usize::from(width.saturating_sub(2)).max(1);
    let rows = UnicodeWidthStr::width(question).div_ceil(inner).clamp(1, 4);
    u16::try_from(rows + 1).unwrap_or(5)
}

/// Rows the `AskUser` sheet needs: question, options, the custom answer
/// entry (+ its input line while typing), help line and borders.
fn ask_user_rows(state: &AskUserState, width: u16) -> u16 {
    let (Some(question), Some(qs)) = (state.current(), state.current_state()) else {
        return 3;
    };
    if state.current_secret().is_some() {
        // question, the masked field, a status line, help and borders
        return ask_question_rows(&question.question, width).saturating_add(3 + 2);
    }
    let items = u16::try_from(question.option.len() + 1).unwrap_or(u16::MAX);
    ask_question_rows(&question.question, width)
        .saturating_add(items)
        .saturating_add(u16::from(qs.custom_mode))
        .saturating_add(1 + 2)
}

/// Render a secret question: the typed value shows only as one bullet per
/// character, never as text.
fn render_secret_question(
    frame: &mut Frame,
    area: Rect,
    state: &AskUserState,
    question: &may_protocol::ask_user::Question,
    qs: &crate::state::AskUserQuestionState,
    blocked: &[&str],
    bg: Option<Color>,
) {
    let Some(secret) = state.current_secret() else {
        return;
    };
    let scope = match secret.scope {
        may_config::secrets::SecretScope::Global => "global",
        may_config::secrets::SecretScope::Session => "this session",
    };
    let title = if state.is_multi() {
        format!(
            " Secret {} ({}/{}) ",
            secret.name,
            state.current_question + 1,
            state.questions.len()
        )
    } else {
        format!(" Secret {} ", secret.name)
    };
    let block = panel(Some(Span::raw(title)), Color::Cyan, bg).title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = render_blocked(frame, inner, blocked);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(ask_question_rows(&question.question, area.width)),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
    frame.render_widget(
        WrappedParagraph::new(Line::from(Span::styled(
            &question.question,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ))),
        chunks[0],
    );
    let columns = UnicodeWidthStr::width(qs.custom_text.as_str());
    let masked = "\u{2022}".repeat(columns);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("  > ", Style::default().fg(Color::Cyan)),
            Span::styled(masked, Style::default().fg(Color::White)),
        ])),
        chunks[1],
    );
    let shown = u16::try_from(columns).unwrap_or(u16::MAX);
    frame.set_cursor_position((
        (chunks[1].x + 4)
            .saturating_add(shown)
            .min(chunks[1].right().saturating_sub(1)),
        chunks[1].y,
    ));
    let status = if qs.declined {
        "declined".to_string()
    } else {
        format!("Stored as ${} for {scope}", secret.name)
    };
    frame.render_widget(
        Paragraph::new(status).style(Style::default().fg(Color::Magenta)),
        chunks[2],
    );
    let close = if state.request.is_none() {
        " | Esc: close (stays open)"
    } else {
        ""
    };
    frame.render_widget(
        Paragraph::new(format!("Enter: store | Del: decline{close}"))
            .style(Style::default().fg(Color::DarkGray))
            .alignment(Alignment::Center),
        chunks[3],
    );
}

/// Render the `AskUser` dialog as a bottom sheet.
fn render_ask_user(
    frame: &mut Frame,
    area: Rect,
    state: &AskUserState,
    blocked: &[&str],
    bg: Option<Color>,
) {
    let Some(question) = state.current() else {
        return;
    };
    let Some(qs) = state.current_state() else {
        return;
    };
    if state.current_secret().is_some() {
        render_secret_question(frame, area, state, question, qs, blocked, bg);
        return;
    }

    // Item count: options + Custom answer
    let opt_count = question.option.len();
    let total_items = opt_count + 1;
    let overlay = area;

    // Build section tabs line for multi-question
    let mut title_spans: Vec<Span> = Vec::new();
    if state.is_multi() {
        for (i, q) in state.questions.iter().enumerate() {
            let label = if q.section.is_empty() {
                format!(" {} ", i + 1)
            } else {
                format!(" {} ", q.section)
            };
            if i == state.current_question {
                title_spans.push(Span::styled(
                    label,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                title_spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
            }
            if i + 1 < state.questions.len() {
                title_spans.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
            }
        }
    }

    let border_title = if state.is_multi() {
        Line::from(title_spans)
    } else if question.multi_select {
        Line::from(" Multiple Choice ")
    } else {
        Line::from(" Single Choice ")
    };

    let block = panel(Some(border_title), Color::Cyan, bg).title_alignment(Alignment::Center);
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let inner = render_blocked(frame, inner, blocked);

    // Layout inner: question + items + optional custom input + help
    let mut constraints = vec![
        Constraint::Length(ask_question_rows(&question.question, area.width)), // question text
        Constraint::Min(1),                                                    // items list
    ];
    if qs.custom_mode {
        constraints.push(Constraint::Length(1)); // custom input
    }
    constraints.push(Constraint::Length(1)); // help text

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    // Render question text
    let q_text = WrappedParagraph::new(Line::from(Span::styled(
        &question.question,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(q_text, chunks[0]);

    // Render items: options + Custom answer
    let visible_height = chunks[1].height as usize;
    let scroll_offset = if qs.cursor >= visible_height {
        qs.cursor - visible_height + 1
    } else {
        0
    };

    let mut items: Vec<ListItem> = Vec::with_capacity(total_items);
    for global_idx in 0..total_items {
        if global_idx < scroll_offset || global_idx >= scroll_offset + visible_height {
            continue;
        }
        let is_cursor = global_idx == qs.cursor;
        let prefix = if is_cursor { "> " } else { "  " };
        let cursor_style = if is_cursor {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        match global_idx.cmp(&opt_count) {
            std::cmp::Ordering::Less => {
                // Regular option
                let is_selected = qs.selections.contains(&global_idx);
                let checkbox = if question.multi_select {
                    if is_selected { "[x] " } else { "[ ] " }
                } else if is_selected {
                    "(*) "
                } else {
                    "( ) "
                };
                let sel_style = if is_selected {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                items.push(ListItem::new(Line::from(vec![
                    Span::styled(prefix, cursor_style),
                    Span::styled(checkbox, sel_style),
                    Span::styled(&question.option[global_idx], cursor_style),
                ])));
            }
            std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => {
                // Custom answer
                let has_custom = !qs.custom_text.is_empty();
                let custom_style = if has_custom {
                    Style::default().fg(Color::Magenta)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let mark = if has_custom { ">> " } else { "   " };
                let label = if has_custom {
                    format!("Custom: {}", qs.custom_text)
                } else {
                    "Custom answer...".to_string()
                };
                items.push(ListItem::new(Line::from(vec![
                    Span::styled(prefix, cursor_style),
                    Span::styled(mark, custom_style),
                    Span::styled(
                        label,
                        if is_cursor {
                            cursor_style
                        } else {
                            custom_style
                        },
                    ),
                ])));
            }
        }
    }
    frame.render_widget(List::new(items), chunks[1]);

    // Custom text input line

    let chunk_idx_help = if qs.custom_mode {
        let input_line = Paragraph::new(Line::from(vec![
            Span::styled("  > ", Style::default().fg(Color::Cyan)),
            Span::styled(&qs.custom_text, Style::default().fg(Color::White)),
        ]));
        frame.render_widget(input_line, chunks[2]);
        let caret_x = chunks[2].x
            + 4
            + u16::try_from(UnicodeWidthStr::width(qs.custom_text.as_str())).unwrap_or(u16::MAX);
        frame.set_cursor_position((
            caret_x.min(chunks[2].right().saturating_sub(1)),
            chunks[2].y,
        ));
        3
    } else {
        2
    };

    // Help text
    let nav = if state.is_multi() {
        " | Tab/l: next | Shift-Tab/H: prev"
    } else {
        ""
    };
    // An open question stays open when its modal closes; a prompt a run
    // blocks on can only be answered.
    let close = if state.request.is_none() {
        " | Esc: close (stays open)"
    } else {
        ""
    };
    let help_text = if question.multi_select {
        format!("Space: toggle | Enter: confirm | j/k: navigate{nav}{close}")
    } else {
        format!("Enter: select | j/k: navigate{nav}{close}")
    };
    let help = Paragraph::new(help_text)
        .style(Style::default().fg(Color::DarkGray))
        .alignment(Alignment::Center);
    if chunk_idx_help < chunks.len() {
        frame.render_widget(help, chunks[chunk_idx_help]);
    }
}

/// Render completion overlay near bottom of screen.
/// Rows the completion overlay lists at most.
const COMPLETION_MAX_ITEMS: usize = 10;

fn render_completion_overlay(frame: &mut Frame, area: Rect, app: &App) {
    let max_items = COMPLETION_MAX_ITEMS;
    let item_count = app.completion.len().min(max_items);
    let height = u16::try_from(item_count + 2).unwrap_or(u16::MAX); // +2 for borders

    // Position overlay near bottom, leaving 2 lines for input/status
    let overlay_y = area.y + area.height.saturating_sub(height + 2);
    let overlay_area = Rect {
        x: area.x,
        y: overlay_y,
        width: area.width,
        height,
    };

    // Clear background
    frame.render_widget(Clear, overlay_area);

    // Build list items
    let selected = app.completion.selected();
    let items: Vec<ListItem> = app
        .completion
        .visible_items(max_items)
        .map(|(idx, item)| {
            let is_selected = idx == selected;
            let style = if is_selected {
                Style::default().bg(Color::Blue).fg(Color::White)
            } else {
                Style::default().fg(Color::White)
            };

            // Format based on completion mode
            let text = match app.completion.mode {
                CompletionMode::Slash => {
                    format!("{:<15} {}", item.label, item.description)
                }
                CompletionMode::File | CompletionMode::None => item.label.clone(),
            };

            ListItem::new(text).style(style)
        })
        .collect();

    let title = match app.completion.mode {
        CompletionMode::Slash => "Commands",
        CompletionMode::File => "Files",
        CompletionMode::None => "",
    };

    let list = List::new(items).block(panel(Some(Span::raw(title)), Color::Cyan, app.band_bg));

    frame.render_widget(list, overlay_area);
}

/// Rect the completion overlay occupies this frame, if it is shown.
fn completion_overlay_rect(app: &App, area: Rect) -> Option<Rect> {
    if !app.completion.is_active() || app.completion.is_empty() {
        return None;
    }
    let item_count = app.completion.len().min(COMPLETION_MAX_ITEMS);
    let height = u16::try_from(item_count + 2).unwrap_or(u16::MAX); // +2 for borders
    // Near the bottom, above the band: its padding rows, the input line,
    // the blank row and the status line.
    let y = area.y + area.height.saturating_sub(height + 5);
    Some(Rect {
        x: area.x,
        y,
        width: area.width,
        height: height.min(area.height),
    })
}

/// Paint the inline image blocks of the view.
///
/// Each block is drawn at its full reserved size or not at all: a block cut
/// by the top or bottom edge used to be re-fitted into the visible rows,
/// which re-encoded (and for kitty re-transmitted) the whole image on every
/// scroll step and showed it squashed. A cut block shows a one-line caption
/// in its visible rows instead. Blocks overlapping an `occluders` rect are
/// skipped so a popup is never painted under.
fn render_inline_images(
    frame: &mut Frame,
    chat_area: Rect,
    image_cache: &mut ahash::AHashMap<String, super::image::ImageState>,
    image_regions: &mut Vec<ImageRegion>,
    placements: &[chat::ImagePlacement],
    occluders: &[Rect],
    events_tx: &crate::event::EventSender,
) {
    use super::streaming_markdown::IMAGE_HEIGHT;

    let view_height = i32::from(chat_area.height);
    let block_height = i32::try_from(IMAGE_HEIGHT).unwrap_or(i32::MAX);
    let indent = 2u16; // Indent from left edge
    for placement in placements {
        let top = placement.top;
        let bottom = top.saturating_add(block_height);
        if bottom <= 0 || top >= view_height {
            continue;
        }
        let width = chat_area.width.saturating_sub(indent * 2);
        if width < 4 {
            continue;
        }
        if top < 0 || bottom > view_height {
            // Caption in the first visible reserved row.
            let y = chat_area.y + u16::try_from(top.max(0)).unwrap_or(0);
            frame.buffer_mut().set_stringn(
                chat_area.x + indent,
                y,
                format!("▏image · {}", placement.caption),
                usize::from(width),
                Style::default().fg(Color::DarkGray),
            );
            continue;
        }
        let image_area = Rect::new(
            chat_area.x + indent,
            chat_area.y + u16::try_from(top).unwrap_or(0),
            width,
            u16::try_from(IMAGE_HEIGHT).unwrap_or(u16::MAX),
        );
        if occluders.iter().any(|rect| rect.intersects(image_area)) {
            continue;
        }

        // Get the cached image state. A miss or a failed fetch leaves the
        // reserved rows blank: draw the caption there so the block is a
        // placeholder, not a void.
        let Some(state) = image_cache.get_mut(&placement.key) else {
            let y = chat_area.y + u16::try_from(top.max(0)).unwrap_or(0);
            frame.buffer_mut().set_stringn(
                chat_area.x + indent,
                y,
                format!("▏image · {}", placement.caption),
                usize::from(width),
                Style::default().fg(Color::DarkGray),
            );
            continue;
        };

        // The fitted rect is what the image actually paints into — it is the
        // click region for the zoom view.
        let fitted = state.fitted(image_area);
        let draw_area = Rect::new(
            image_area.x,
            image_area.y,
            fitted.width.min(image_area.width),
            fitted.height.min(image_area.height),
        );

        super::image::render_image(frame, image_area, state, &placement.key, events_tx);
        image_regions.push(ImageRegion {
            rect: draw_area,
            key: placement.key.clone(),
            caption: placement.caption.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat::{ChatStream, ImagePlacement, UnifiedRenderContext, render_unified};
    use super::super::chat_layout::ChatLayout;
    use super::super::image::{ImageState, render_image};
    use super::super::test_screen::{IMAGE_MARK, ScreenBackend, buffer_screen};
    use super::{job_row_detail, render_inline_images};
    use crate::app::ImageRegion;
    use crate::state::{AppMode, AskUserState, LaunchGrantState, RepoTrustState};
    use ratatui::Terminal;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui_image::picker::{Picker, ProtocolType};
    use std::path::PathBuf;

    fn job(status: aither_sandbox::JobStatus, age_secs: u64) -> aither_sandbox::JobInfo {
        aither_sandbox::JobInfo {
            pid: 1,
            execution_key: String::new(),
            script: "true".to_string(),
            interpreter: aither_sandbox::Interpreter::Shell,
            place: aither_sandbox::JobPlace::Host,
            mode: aither_sandbox::SandboxMode::default(),
            started_at: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(age_secs))
                .expect("instant in range"),
            status,
            output_path: None,
            timeout: None,
            pty: false,
            file_monitor: false,
        }
    }

    /// A finished job's row carries no elapsed time, so it is the same on
    /// every refresh; a running job's row still does.
    #[test]
    fn only_a_running_job_row_shows_elapsed_time() {
        let done = job(
            aither_sandbox::JobStatus::Completed {
                exit_code: 0,
                delivery: aither_sandbox::Delivery::Taken,
            },
            135,
        );
        assert_eq!(job_row_detail(&done, "exit 0"), "    exit 0 · pid 1");
        let running = job(aither_sandbox::JobStatus::Running, 135);
        assert!(job_row_detail(&running, "running").contains("2m"));
    }

    /// A link in a user message, drawn as the chat column draws it, is
    /// painted (underlined when hovered) on the cells the frame shows.
    #[test]
    fn hovered_link_in_user_message_is_painted() {
        let mut chat = ChatStream::new();
        chat.push_user("see https://example.com/docs and /etc/hosts", Vec::new(), 0);
        let mut layout = ChatLayout::default();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        let mut painted = None;
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_unified(
                    frame,
                    area,
                    &chat,
                    &mut layout,
                    usize::MAX,
                    UnifiedRenderContext {
                        selected_tool: None,
                        content_height_out: None,
                        view_height_out: None,
                        input_ctx: None,
                        input_caret_active: false,
                        queue_ctx: None,
                        status_ctx: None,
                        images_supported: true,
                        hide_todos: false,
                        image_positions_out: None,
                        spinner_frame: 0,
                        band_bg: None,
                        sandbox_dir: None,
                    },
                );
                let content = super::super::band::inset(area);
                let runs = layout.link_runs(0, usize::from(area.height), content);
                assert!(!runs.is_empty(), "the user message has link runs");
                let hovered = runs[0].hit.id;
                super::super::links::paint(frame.buffer_mut(), &runs, Some(hovered));
                painted = Some((frame.buffer_mut().clone(), runs));
            })
            .unwrap();
        let (buf, runs) = painted.expect("drawn");
        let first = &runs[0];
        assert!(
            buf[(first.x, first.y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "hovered run at ({}, {}) not underlined; screen: {:#?}",
            first.x,
            first.y,
            buffer_screen(&buf)
        );
    }

    #[allow(deprecated)] // a fixed font size keeps the test off the real terminal
    fn image_state(protocol: ProtocolType) -> ImageState {
        let mut picker = Picker::from_fontsize(ratatui_image::FontSize {
            width: 10,
            height: 20,
        });
        picker.set_protocol_type(protocol);
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            100,
            image::Rgb([200, 40, 40]),
        ));
        ImageState {
            proto: crate::ui::image::ImageProtocol::Other(picker.new_resize_protocol(image)),
        }
    }

    /// Text drawn around an image must keep updating while the image stays
    /// on screen. The protocols pack an escape sequence (base64 payload for
    /// sixel/iTerm2) into one cell whose computed width made the buffer diff
    /// skip up to thousands of following cells: the rows below the image
    /// kept showing old text.
    #[test]
    fn text_around_an_image_keeps_updating() {
        for protocol in [
            ProtocolType::Kitty,
            ProtocolType::Sixel,
            ProtocolType::Iterm2,
        ] {
            let mut state = image_state(protocol);
            let (tx, rx) = async_channel::unbounded();
            let mut terminal = Terminal::new(ScreenBackend::new(40, 16)).unwrap();
            let image_area = Rect::new(2, 2, 20, 6);
            for fill in ['a', 'b', 'c'] {
                let mut truth = Buffer::empty(Rect::new(0, 0, 40, 16));
                // Off-draw encodes return through the event channel; the app
                // loop draws again once they land, so draw until none are
                // left encoding.
                for _ in 0..3 {
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            let row: String = std::iter::repeat_n(fill, 40).collect();
                            for y in 0..area.height {
                                frame.buffer_mut().set_string(
                                    0,
                                    y,
                                    &row,
                                    ratatui::style::Style::default(),
                                );
                            }
                            render_image(frame, image_area, &mut state, "test-image", &tx);
                            truth.clone_from(frame.buffer_mut());
                        })
                        .unwrap();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    let mut applied = false;
                    while matches!(state.proto, crate::ui::image::ImageProtocol::Encoding) {
                        match rx.try_recv() {
                            Ok(crate::event::AppEvent::ImageEncoded { proto, .. }) => {
                                state.proto = crate::ui::image::ImageProtocol::Other(proto.0);
                                applied = true;
                            }
                            Ok(_) | Err(_) if std::time::Instant::now() < deadline => {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            Ok(_) | Err(_) => break,
                        }
                    }
                    if !applied {
                        break;
                    }
                }
                let shown = terminal.backend().screen();
                let expected = buffer_screen(&truth);
                for y in 0..16u16 {
                    // Rows the image covers hold skip cells the terminal
                    // paints itself; compare everything else.
                    if (image_area.top()..image_area.bottom()).contains(&y) {
                        let (shown_row, expected_row) =
                            (&shown[usize::from(y)], &expected[usize::from(y)]);
                        let right_shown: String = shown_row
                            .chars()
                            .skip(usize::from(image_area.right()))
                            .collect();
                        let right_expected: String = expected_row
                            .chars()
                            .skip(usize::from(image_area.right()))
                            .collect();
                        assert_eq!(
                            right_shown, right_expected,
                            "{protocol:?} fill={fill} row={y} right of image"
                        );
                        continue;
                    }
                    assert_eq!(
                        shown[usize::from(y)],
                        expected[usize::from(y)],
                        "{protocol:?} fill={fill} row={y}"
                    );
                }
                assert!(
                    shown[usize::from(image_area.y)].contains(IMAGE_MARK),
                    "{protocol:?}: image not drawn"
                );
            }
        }
    }

    fn transcript() -> ChatStream {
        use std::fmt::Write as _;
        let mut chat = ChatStream::new();
        chat.push_user("show me", Vec::new(), 0);
        let mut reply = String::from("Here:\n\n![chart](chart.png)\n\n");
        for index in 0..40 {
            let _ = writeln!(reply, "line {index} after the image\n");
        }
        chat.push_text(&reply);
        chat.end_text();
        chat
    }

    /// Draw the transcript at `scroll` with the inline image overlay, as
    /// `layout::render` does, asserting the terminal matches the frame.
    fn draw(
        terminal: &mut Terminal<ScreenBackend>,
        chat: &ChatStream,
        layout: &mut ChatLayout,
        cache: &mut ahash::AHashMap<String, ImageState>,
        scroll: usize,
    ) -> (Vec<String>, Vec<ImageRegion>) {
        let mut regions = Vec::new();
        let mut truth = None;
        let (tx, rx) = async_channel::unbounded();
        // The app's event loop draws again after an off-draw encode lands;
        // repeat until no protocol is left encoding.
        for _ in 0..4 {
            regions.clear();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let mut placements: Vec<ImagePlacement> = Vec::new();
                    render_unified(
                        frame,
                        area,
                        chat,
                        layout,
                        scroll,
                        UnifiedRenderContext {
                            selected_tool: None,
                            content_height_out: None,
                            view_height_out: None,
                            input_ctx: None,
                            input_caret_active: false,
                            queue_ctx: None,
                            status_ctx: None,
                            images_supported: true,
                            hide_todos: false,
                            image_positions_out: Some(&mut placements),
                            spinner_frame: 0,
                            band_bg: None,
                            sandbox_dir: None,
                        },
                    );
                    render_inline_images(frame, area, cache, &mut regions, &placements, &[], &tx);
                    truth = Some(frame.buffer_mut().clone());
                })
                .unwrap();
            // Apply off-draw encodes the way the app loop does, waiting for
            // any encode still in flight before deciding whether to redraw.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut applied = false;
            loop {
                match rx.try_recv() {
                    Ok(crate::event::AppEvent::ImageEncoded { key, proto }) => {
                        if let Some(state) = cache.get_mut(&key) {
                            state.proto = crate::ui::image::ImageProtocol::Other(proto.0);
                        }
                        applied = true;
                    }
                    Ok(_) | Err(_)
                        if cache.values().any(|state| {
                            matches!(state.proto, crate::ui::image::ImageProtocol::Encoding)
                        }) && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Ok(_) | Err(_) => break,
                }
            }
            if !applied {
                break;
            }
        }
        let shown = terminal.backend().screen();
        let truth = buffer_screen(&truth.expect("drawn"));
        // Skip cells inside an image are painted by the terminal itself.
        for (y, (shown_row, truth_row)) in shown.iter().zip(&truth).enumerate() {
            let y = u16::try_from(y).unwrap();
            if regions
                .iter()
                .any(|r| (r.rect.top()..r.rect.bottom()).contains(&y))
            {
                continue;
            }
            assert_eq!(shown_row, truth_row, "scroll={scroll} row={y}");
        }
        (shown, regions)
    }

    /// Scrolling an image out of view leaves no image cell behind, and an
    /// image cut by the view edge is not drawn squashed into what remains:
    /// its visible rows show a caption.
    #[test]
    fn scrolled_out_image_leaves_no_cells() {
        let chat = transcript();
        let mut cache = ahash::AHashMap::new();
        cache.insert("chart.png".to_string(), image_state(ProtocolType::Kitty));
        let mut terminal = Terminal::new(ScreenBackend::new(50, 20)).unwrap();
        let mut layout = ChatLayout::default();

        let (shown, regions) = draw(&mut terminal, &chat, &mut layout, &mut cache, 0);
        assert_eq!(regions.len(), 1, "image visible at the top");
        assert!(shown.iter().any(|row| row.contains(IMAGE_MARK)));

        // Cut by the top edge: caption only, no protocol cells.
        let (shown, regions) = draw(&mut terminal, &chat, &mut layout, &mut cache, 7);
        assert!(regions.is_empty());
        assert!(
            !shown.iter().any(|row| row.contains(IMAGE_MARK)),
            "{shown:#?}"
        );
        assert!(shown[0].contains("image · chart.png"), "{shown:#?}");

        // Fully out of view.
        let (shown, regions) = draw(&mut terminal, &chat, &mut layout, &mut cache, 30);
        assert!(regions.is_empty());
        assert!(
            !shown.iter().any(|row| row.contains(IMAGE_MARK)),
            "{shown:#?}"
        );

        // Back in view.
        let (shown, regions) = draw(&mut terminal, &chat, &mut layout, &mut cache, 0);
        assert_eq!(regions.len(), 1);
        assert!(shown.iter().any(|row| row.contains(IMAGE_MARK)));
    }

    fn launch_grant() -> AppMode {
        AppMode::LaunchGrant(LaunchGrantState {
            path: PathBuf::from("/work/dir"),
            config_path: PathBuf::from("/cfg/workspace.toml"),
            selected: 0,
        })
    }

    fn repo_trust() -> AppMode {
        let worktree = PathBuf::from("/work/repo");
        let kind = may_config::repo_kind::RepoKind::Git;
        AppMode::RepoTrust(RepoTrustState {
            ask: AskUserState::for_open_question(may_client::trust::question_for(&kind, &worktree)),
            worktree,
            kind,
            config_path: PathBuf::from("/cfg/workspace.toml"),
        })
    }

    /// The `/permission` sheet cancels on Esc.
    #[test]
    fn gate_hint_esc_cancels_the_sheet() {
        let hint = |mode: &AppMode| {
            let lines = super::gate_lines(mode).expect("gate lines");
            lines
                .last()
                .expect("hint line")
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        assert!(hint(&launch_grant()).contains("esc Cancel"));
        assert!(hint(&repo_trust()).contains("esc Cancel"));
    }

    /// The `/permission` sheet renders the decision inside a bordered box,
    /// not over the whole frame.
    #[test]
    fn permission_gate_renders_as_a_bordered_sheet() {
        let mode = launch_grant();
        let mut terminal = Terminal::new(ScreenBackend::new(60, 20)).unwrap();
        terminal
            .draw(|frame| {
                super::render_gate_sheet(frame, Rect::new(0, 4, 60, 16), &mode, None);
            })
            .unwrap();
        let shown = terminal.backend().screen();
        assert!(shown[4].contains("Workspace Access"), "{shown:#?}");
        assert!(
            shown
                .iter()
                .any(|row| row.contains("Do you trust the contents of this project?")),
            "{shown:#?}"
        );
        assert!(
            shown
                .iter()
                .any(|row| row.contains("> Yes, I trust this folder")),
            "{shown:#?}"
        );
        // The sheet's row count covers exactly its content plus the border.
        assert_eq!(super::gate_sheet_rows(&mode), 14);
    }

    #[test]
    fn sheets_take_what_they_need_and_leave_the_chat_rows() {
        use super::{MIN_CHAT_ROWS, fit_sheet};
        // Short content: exactly its rows.
        assert_eq!(fit_sheet(9, 24, 40), 9);
        // Long content: capped, chat keeps its rows.
        assert_eq!(fit_sheet(200, 24, 40), 24);
        assert_eq!(fit_sheet(200, 30, 30), 30 - MIN_CHAT_ROWS);
        // A tiny terminal still shows a usable sheet.
        assert_eq!(fit_sheet(200, 4, 8), 5);
        assert_eq!(fit_sheet(1, 4, 8), 3);
        assert_eq!(fit_sheet(200, 2, 2), 2);
    }

    /// An occluding rect (a sheet or overlay) keeps the image off-screen.
    #[test]
    fn occluded_image_is_not_drawn() {
        let chat = transcript();
        let mut cache = ahash::AHashMap::new();
        cache.insert("chart.png".to_string(), image_state(ProtocolType::Kitty));
        let mut layout = ChatLayout::default();
        let mut terminal = Terminal::new(ScreenBackend::new(50, 20)).unwrap();
        let mut regions = Vec::new();
        let (tx, _rx) = async_channel::unbounded();
        terminal
            .draw(|frame| {
                let area = frame.area();
                let mut placements = Vec::new();
                render_unified(
                    frame,
                    area,
                    &chat,
                    &mut layout,
                    0,
                    UnifiedRenderContext {
                        selected_tool: None,
                        content_height_out: None,
                        view_height_out: None,
                        input_ctx: None,
                        input_caret_active: false,
                        queue_ctx: None,
                        status_ctx: None,
                        images_supported: true,
                        hide_todos: false,
                        image_positions_out: Some(&mut placements),
                        spinner_frame: 0,
                        band_bg: None,
                        sandbox_dir: None,
                    },
                );
                let occluder = Rect::new(0, 4, 50, 3);
                render_inline_images(
                    frame,
                    area,
                    &mut cache,
                    &mut regions,
                    &placements,
                    &[occluder],
                    &tx,
                );
            })
            .unwrap();
        assert!(regions.is_empty());
        assert!(
            !terminal
                .backend()
                .screen()
                .iter()
                .any(|row| row.contains(IMAGE_MARK))
        );
    }

    #[test]
    fn image_view_popup_hugs_the_image_and_leaves_a_margin() {
        let area = Rect::new(0, 0, 100, 40);
        let popup = super::image_view_popup(area, 90, 30);
        assert_eq!(popup, Rect::new(4, 3, 92, 33));
    }

    #[test]
    fn image_view_popup_grows_to_the_title_on_a_narrow_image() {
        let area = Rect::new(0, 0, 80, 24);
        let popup = super::image_view_popup(area, 10, 6);
        let title_min = u16::try_from(unicode_width::UnicodeWidthStr::width(
            super::IMAGE_VIEW_TITLE,
        ))
        .unwrap()
            + super::IMAGE_VIEW_H_CHROME;
        assert_eq!(popup.width, title_min);
        assert_eq!(popup.height, 9);
        assert_eq!(popup.x, (80 - title_min) / 2);
        assert_eq!(popup.y, 7);
    }

    #[test]
    fn image_view_popup_clamps_to_the_margin_box() {
        let area = Rect::new(0, 0, 50, 20);
        let popup = super::image_view_popup(area, 400, 400);
        assert_eq!(popup, Rect::new(2, 2, 46, 16));
    }

    #[test]
    fn image_view_popup_never_exceeds_a_tiny_margin_box() {
        let area = Rect::new(0, 0, 8, 6);
        let popup = super::image_view_popup(area, 400, 400);
        assert_eq!(popup, Rect::new(2, 2, 4, 2));
    }

    #[test]
    fn dim_area_darkens_rgb_and_veils_reset_background() {
        use ratatui::style::{Color, Modifier};

        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        buf[(0, 0)]
            .set_fg(Color::Rgb(200, 100, 50))
            .set_bg(Color::Rgb(80, 80, 80));
        buf[(1, 0)].set_fg(Color::White).set_bg(Color::Reset);
        super::dim_area(&mut buf, Rect::new(0, 0, 3, 1));
        assert_eq!(buf[(0, 0)].fg, Color::Rgb(125, 62, 31));
        assert_eq!(buf[(0, 0)].bg, Color::Rgb(50, 50, 50));
        assert_eq!(buf[(1, 0)].fg, Color::DarkGray);
        assert_eq!(buf[(1, 0)].bg, super::IMAGE_VIEW_VEIL);
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(buf[(1, 0)].modifier.contains(Modifier::DIM));
    }

    /// CJK text at which ratatui's own word wrapper ends rows with a
    /// double-width glyph past the area at many widths.
    const OVERFLOWING_CJK: &str = "x 编译整个工作区并运行所有单元测试，确认没有回归并检查代码风格";

    /// Draw one frame of `render` into `area` of `terminal` and check it:
    /// the terminal shows exactly the rendered frame, and every wide glyph
    /// inside `area` keeps its trailing half inside `area` on a blank cell
    /// (never on a border, a neighbour or the next row).
    fn draw_checked(
        terminal: &mut Terminal<ScreenBackend>,
        area: Rect,
        render: impl FnOnce(&mut ratatui::Frame, Rect),
    ) {
        let mut truth = None;
        terminal
            .draw(|frame| {
                render(frame, area);
                truth = Some(frame.buffer_mut().clone());
            })
            .unwrap();
        let buf = truth.expect("frame drawn");
        assert_eq!(terminal.backend().screen(), buffer_screen(&buf));
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let symbol = buf[(x, y)].symbol();
                if unicode_width::UnicodeWidthStr::width(symbol) < 2 {
                    continue;
                }
                assert!(
                    x + 1 < area.right() && buf[(x + 1, y)].symbol() == " ",
                    "wide glyph {symbol:?} at ({x}, {y}) overflows {area:?}: {:#?}",
                    buffer_screen(&buf)
                );
            }
        }
    }

    /// A bordered popup (the workspace, quit and permission dialogs, the
    /// help sheet) wraps its text inside the border at every width.
    #[test]
    fn bordered_popup_wraps_inside_its_border() {
        for width in 12u16..=44 {
            let mut terminal = Terminal::new(ScreenBackend::new(width, 24)).unwrap();
            draw_checked(&mut terminal, Rect::new(0, 0, width, 24), |frame, area| {
                super::render_workspace_confirm(
                    frame,
                    area,
                    "/工作区/项目/源代码目录",
                    OVERFLOWING_CJK,
                    None,
                );
            });
        }
    }

    /// The btw sheet's answer, streamed with a frame per chunk and then
    /// scrolled, wraps inside the popup at every width.
    #[test]
    fn streamed_btw_answer_wraps_inside_the_popup() {
        for width in 12u16..=44 {
            let mut terminal = Terminal::new(ScreenBackend::new(width, 20)).unwrap();
            let area = Rect::new(0, 0, width, 20);
            let mut state = crate::state::BtwState {
                input: "为什么？".to_string(),
                loading: true,
                ..crate::state::BtwState::default()
            };
            let mut rest = OVERFLOWING_CJK;
            while !rest.is_empty() {
                let split = rest.char_indices().nth(3).map_or(rest.len(), |(i, _)| i);
                let (chunk, tail) = rest.split_at(split);
                state.answer.push_str(chunk);
                draw_checked(&mut terminal, area, |frame, area| {
                    super::render_btw_popup(frame, area, &state, None);
                });
                rest = tail;
            }
            state.loading = false;
            state.done = true;
            for scroll in [1, 3, 0] {
                state.scroll = scroll;
                draw_checked(&mut terminal, area, |frame, area| {
                    super::render_btw_popup(frame, area, &state, None);
                });
            }
        }
    }

    /// A structured report renders as a gauge over the grouped items.
    #[test]
    fn progress_report_renders_as_bar_and_grouped_items() {
        let state = crate::state::ProgressState {
            report: Some(may_protocol::progress::ProgressReport {
                done: 2,
                total: 5,
                waiting_to_land: vec!["合并 PR".to_string()],
                waiting_on_other: vec![],
                not_started: vec!["ドキュメントを更新する".to_string()],
                waiting_on_user: vec!["릴리스 승인".to_string()],
            }),
            ..crate::state::ProgressState::default()
        };
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 16)).unwrap();
        terminal
            .draw(|frame| super::render_progress_popup(frame, frame.area(), &state, None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        assert!(rows[1].contains("2/5"), "the bar row: {:?}", rows[1]);
        let filled = (0..buffer.area.width)
            .filter(|&x| buffer[(x, 1)].fg == ratatui::style::Color::Green)
            .count();
        let unfilled = (0..buffer.area.width)
            .filter(|&x| buffer[(x, 1)].fg == ratatui::style::Color::DarkGray)
            .count();
        assert!(
            filled > 0 && unfilled > filled,
            "2 of 5 fills under half the bar: {filled} of {}",
            filled + unfilled
        );
        // A wide glyph's trailing cell reads back as a space: compare
        // without whitespace.
        let text: String = rows.join("\n").split_whitespace().collect();
        for needle in [
            "Waitingtoland",
            "合并PR",
            "Notstarted",
            "ドキュメントを更新する",
            "Waitingonyou",
            "릴리스승인",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }
        assert!(
            !text.contains("Waitingonsomethingelse"),
            "empty group hidden"
        );
    }

    /// An `ask_user` question, drawn without a border of its own, wraps
    /// inside the sheet at every width.
    #[test]
    fn ask_user_question_wraps_inside_the_sheet() {
        let state = AskUserState::for_open_question(
            may_protocol::session_runtime::PersistedAskUserRequest {
                id: "q1".to_string(),
                questions: vec![may_protocol::session_runtime::PersistedAskUserQuestion {
                    section: "构建".to_string(),
                    question: OVERFLOWING_CJK.to_string(),
                    option: vec!["继续".to_string(), "停止".to_string()],
                    multi_select: false,
                    secret: None,
                }],
            },
        );
        for width in 12u16..=44 {
            let mut terminal = Terminal::new(ScreenBackend::new(width, 16)).unwrap();
            draw_checked(&mut terminal, Rect::new(0, 0, width, 16), |frame, area| {
                super::render_ask_user(frame, area, &state, &[], None);
            });
        }
    }

    /// The rows a question blocks are listed under it, CJK titles included,
    /// and the list stays inside the sheet at every width.
    #[test]
    fn ask_user_lists_the_rows_it_blocks() {
        let state = AskUserState::for_open_question(
            may_protocol::session_runtime::PersistedAskUserRequest {
                id: "q1".to_string(),
                questions: vec![may_protocol::session_runtime::PersistedAskUserQuestion {
                    section: String::new(),
                    question: "选哪个数据库?".to_string(),
                    option: vec!["PostgreSQL".to_string(), "SQLite".to_string()],
                    multi_select: false,
                    secret: None,
                }],
            },
        );
        let blocked = ["迁移数据库", "データベース設計", "스키마 문서", "extra row"];
        let mut terminal = Terminal::new(ScreenBackend::new(40, 14)).unwrap();
        draw_checked(&mut terminal, Rect::new(0, 0, 40, 14), |frame, area| {
            super::render_ask_user(frame, area, &state, &blocked, None);
        });
        let text: String = terminal
            .backend()
            .screen()
            .join("\n")
            .split_whitespace()
            .collect();
        for needle in [
            "BLOCKS迁移数据库",
            "BLOCKSデータベース設計",
            "BLOCKS스키마문서",
            "BLOCKS+1more",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }
        for width in 12u16..=44 {
            let mut terminal = Terminal::new(ScreenBackend::new(width, 14)).unwrap();
            draw_checked(&mut terminal, Rect::new(0, 0, width, 14), |frame, area| {
                super::render_ask_user(frame, area, &state, &blocked, None);
            });
        }
    }

    fn permission_screen(state: &crate::state::PermissionConfirmState) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        terminal
            .draw(|frame| {
                super::render_permission_confirm(
                    frame,
                    frame.area(),
                    state,
                    &super::super::highlight::Highlighting::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// An `unsafe` approval for an edit shows the file and its diff, and the
    /// raw script one key away.
    #[test]
    fn the_approval_prompt_for_an_edit_shows_the_file_and_diff() {
        let script = "apply_patch <<'P'\n*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** End Patch\nP\n";
        let mut state = crate::state::PermissionConfirmState {
            request_id: "r".to_string(),
            request: may_protocol::session_runtime::PersistedPermissionRequestPayload::new(
                may_protocol::permission::PermissionRequestMode::Unsafe,
                script.to_string(),
                None,
                None,
            ),
            show_script: false,
        };
        let screen = permission_screen(&state).join("\n");
        assert!(screen.contains("Edited src/a.rs"), "{screen}");
        assert!(screen.contains("- old"), "{screen}");
        assert!(screen.contains("+ new"), "{screen}");
        assert!(screen.contains("[S] Raw script"), "{screen}");
        assert!(!screen.contains("*** Begin Patch"), "{screen}");
        state.show_script = true;
        let screen = permission_screen(&state).join("\n");
        assert!(screen.contains("*** Begin Patch"), "{screen}");
        assert!(screen.contains("[S] Diff"), "{screen}");
    }

    #[test]
    fn the_approval_prompt_for_a_filtered_search_shows_whole_summary_and_raw_script() {
        let script = "rg foo src | head -20";
        let state = crate::state::PermissionConfirmState {
            request_id: "r".to_string(),
            request: may_protocol::session_runtime::PersistedPermissionRequestPayload::new(
                may_protocol::permission::PermissionRequestMode::Unsafe,
                script.to_string(),
                None,
                None,
            ),
            show_script: false,
        };
        let screen = permission_screen(&state).join("\n");
        assert!(screen.contains("Search for \"foo\" in src"), "{screen}");
        assert!(screen.contains("rg foo src | head -20"), "{screen}");
        assert!(!screen.contains("| $ head"), "{screen}");
    }

    /// The full-screen tool details view wraps a command's CJK output
    /// inside its border at every width and scroll offset.
    #[test]
    fn tool_details_wrap_inside_the_border() {
        use super::super::chat::{TerminalCallInfo, ToolDisplay, ToolStatus};
        let mut output = TerminalCallInfo::new("cargo test".to_string());
        output.output = [OVERFLOWING_CJK; 4].join("\n");
        let display = ToolDisplay::Terminal {
            description: "运行测试".to_string(),
            command: "cargo test --workspace".to_string(),
            mode: aither_sandbox::SandboxMode::Sandboxed,
            location: None,
            interpreter: aither_sandbox::Interpreter::Shell,
            reading: None,
            card: None,
            status: ToolStatus::Done,
            output: Some(output),
            diffs: Vec::new(),
            pinned: None,
        };
        for width in 12u16..=44 {
            let mut terminal = Terminal::new(ScreenBackend::new(width, 18)).unwrap();
            for scroll in [0, 2, 5] {
                draw_checked(&mut terminal, Rect::new(0, 0, width, 18), |frame, area| {
                    super::super::chat::render_tool_fullscreen(frame, area, &display, scroll, None);
                });
            }
        }
    }

    #[test]
    fn prompt_preview_cuts_mixed_cjk_text_to_one_row() {
        use unicode_width::UnicodeWidthStr as _;

        for unit in ["你好世界", "こんにちは", "안녕하세요", "x👍🏽"] {
            let preview = super::prompt_preview(&unit.repeat(40));
            assert!(preview.ends_with('…'), "{unit}");
            assert!(preview.width() <= 72, "{unit}: {preview}");
        }
        assert_eq!(super::prompt_preview("  你好\n世界"), "你好");
    }

    #[test]
    fn search_line_places_cursor_at_start_when_empty_and_after_query() {
        use unicode_width::UnicodeWidthStr as _;

        let area = Rect::new(5, 2, 40, 2);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 10)).unwrap();

        terminal
            .draw(|frame| super::render_search_line(frame, area, ""))
            .unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            ratatui::layout::Position::new(area.x, area.y)
        );
        let buf = terminal.backend().buffer();
        let row: String = (area.x..area.right())
            .map(|x| buf[(x, area.y)].symbol())
            .collect();
        assert!(row.starts_with("Type to search..."), "{row:?}");

        let query = "模型 モデル 모델";
        terminal
            .draw(|frame| super::render_search_line(frame, area, query))
            .unwrap();
        let expected_x = area.x + 8 + u16::try_from(query.width()).unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            ratatui::layout::Position::new(expected_x, area.y)
        );
    }

    #[test]
    fn unsafe_approval_prompt_displays_model_description_and_raw_script_when_auxiliary_commands_ran()
     {
        let script = "D=/tmp/work\ncat $D/in.txt\ncat > $D/out.md <<'EOF'\nhello\nEOF";
        let mut request = may_protocol::session_runtime::PersistedPermissionRequestPayload::new(
            may_protocol::permission::PermissionRequestMode::Unsafe,
            script.to_string(),
            None,
            None,
        );
        request.description = Some("Write rescue notes outside sandbox".to_string());
        let state = crate::state::PermissionConfirmState {
            request_id: "p-unsafe".to_string(),
            request,
            show_script: false,
        };
        let screen = permission_screen(&state).join("\n");
        assert!(
            screen.contains("reason: Write rescue notes outside sandbox"),
            "{screen}"
        );
        assert!(
            screen.contains("cat $D/in.txt"),
            "auxiliary reads alongside an edit must still display the raw script:\n{screen}"
        );
    }

    #[test]
    fn model_selector_spans_render_display_name_and_gray_provider() {
        use ratatui::style::{Color, Style};

        let primary = Style::default().fg(Color::White);
        let gray = Style::default().fg(Color::DarkGray);

        let known = super::model_selector_spans("grok::grok-4.7", primary, gray);
        assert_eq!(known.len(), 2);
        assert_eq!(known[0].content.as_ref(), "Grok 4.7");
        assert_eq!(known[0].style, primary);
        assert_eq!(known[1].content.as_ref(), " [grok]");
        assert_eq!(known[1].style, gray);

        let hyphen = super::model_selector_spans("devin::grok-4-7", primary, gray);
        assert_eq!(hyphen[0].content.as_ref(), "Grok 4.7");
        assert_eq!(hyphen[1].content.as_ref(), " [devin]");
        assert_eq!(hyphen[1].style, gray);

        let unknown = super::model_selector_spans("devin::swe-2-1", primary, gray);
        assert_eq!(unknown[0].content.as_ref(), "swe-2-1");
        assert_eq!(unknown[1].content.as_ref(), " [devin]");
        assert_eq!(unknown[1].style, gray);
    }
}
