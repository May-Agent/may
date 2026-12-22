use crossterm::event::KeyCode;

use crate::app::{App, SendAction};
use crate::state::{AppMode, AuthReturn, LOGIN_PROVIDERS};
use crate::state::{
    ChatgptAuthStatus, CopilotAuthStatus, GrokAuthStatus, McpAddMode, OpenrouterAuthStatus,
    SkillAddMode, SshAddMode,
};

pub fn handle_copilot_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.copilot_auth_status = None;
            app.mode = app.auth_return_mode();
        }
        KeyCode::Enter => {
            if let Some(CopilotAuthStatus::WaitingForUser {
                user_code,
                verification_uri,
            }) = &app.copilot_auth_status
            {
                return Some(SendAction::OpenCopilotAuthUrl {
                    url: verification_uri.clone(),
                    code: user_code.clone(),
                });
            }
            if matches!(
                app.copilot_auth_status,
                Some(CopilotAuthStatus::Success | CopilotAuthStatus::Failed(_))
            ) {
                app.copilot_auth_status = None;
                app.mode = app.auth_return_mode();
            }
        }
        _ => {}
    }
    None
}

pub fn handle_chatgpt_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.chatgpt_auth_status = None;
            app.mode = app.auth_return_mode();
        }
        KeyCode::Enter => match &app.chatgpt_auth_status {
            Some(ChatgptAuthStatus::WaitingForCallback { url }) => {
                return Some(SendAction::OpenChatgptAuthUrl {
                    url: url.clone(),
                    code: String::new(),
                });
            }
            Some(ChatgptAuthStatus::WaitingForUser {
                user_code,
                verification_uri,
            }) => {
                return Some(SendAction::OpenChatgptAuthUrl {
                    url: verification_uri.clone(),
                    code: user_code.clone(),
                });
            }
            Some(ChatgptAuthStatus::Success | ChatgptAuthStatus::Failed(_)) => {
                app.chatgpt_auth_status = None;
                app.mode = app.auth_return_mode();
            }
            Some(ChatgptAuthStatus::Working) | None => {}
        },
        _ => {}
    }
    None
}

/// Key handling for the local Quotio connection flow.
pub fn handle_quotio_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.quotio_auth_status = None;
            app.mode = app.auth_return_mode();
        }
        KeyCode::Enter => {
            if matches!(
                app.quotio_auth_status,
                Some(
                    crate::state::QuotioAuthStatus::Success { .. }
                        | crate::state::QuotioAuthStatus::Failed { .. }
                )
            ) {
                app.quotio_auth_status = None;
                app.mode = app.auth_return_mode();
            }
        }
        _ => {}
    }
    None
}

/// Key handling for the `/login` provider picker.
pub fn handle_login_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.mode = AppMode::Chat;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.login_selected = app.login_selected.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.login_selected + 1 < LOGIN_PROVIDERS.len() {
                app.login_selected += 1;
            }
        }
        KeyCode::Enter => {
            app.auth_return = AuthReturn::Login;
            return match LOGIN_PROVIDERS.get(app.login_selected).map(|p| p.id) {
                Some("chatgpt") => Some(SendAction::StartChatgptAuth),
                Some("grok") => Some(SendAction::StartGrokAuth),
                Some("openrouter") => Some(SendAction::StartOpenrouterAuth),
                Some("quotio") => Some(SendAction::StartQuotioAuth),
                Some("github") => {
                    app.mode = AppMode::ForgeAuth;
                    app.forge_auth = Some(crate::state::ForgeAuthStep::PickMode {
                        host: "github.com".to_string(),
                        selected: 0,
                        configured: false,
                    });
                    None
                }
                Some("gitlab") => {
                    app.mode = AppMode::ForgeAuth;
                    app.forge_auth = Some(crate::state::ForgeAuthStep::Host {
                        input: "gitlab.com".to_string(),
                    });
                    None
                }
                _ => None,
            };
        }
        _ => {}
    }
    None
}

/// The forge login modes `PickMode` offers, in display order.
const FORGE_MODES: &[(&str, &str)] = &[
    ("token", "Personal access token"),
    ("oauth", "OAuth device flow"),
    ("cli", "The host's own CLI login"),
];

/// Key handling for a forge host's login (`AppMode::ForgeAuth`).
pub fn handle_forge_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    use crate::state::ForgeAuthStep as Step;
    match (code, app.forge_auth.clone()) {
        (KeyCode::Esc, _) => {
            app.forge_auth = None;
            app.mode = AppMode::Login;
        }
        (
            KeyCode::Up | KeyCode::Char('k'),
            Some(Step::PickMode {
                host,
                selected,
                configured,
            }),
        ) => {
            app.forge_auth = Some(Step::PickMode {
                host,
                selected: selected.saturating_sub(1),
                configured,
            });
        }
        (
            KeyCode::Down | KeyCode::Char('j'),
            Some(Step::PickMode {
                host,
                selected,
                configured,
            }),
        ) => {
            let rows = FORGE_MODES.len() + usize::from(configured);
            app.forge_auth = Some(Step::PickMode {
                host,
                selected: (selected + 1).min(rows.saturating_sub(1)),
                configured,
            });
        }
        (
            KeyCode::Enter,
            Some(Step::PickMode {
                host,
                selected,
                configured,
            }),
        ) => match FORGE_MODES.get(selected) {
            Some(("token", _)) => {
                app.forge_auth = Some(Step::Token {
                    host,
                    input: String::new(),
                });
            }
            Some(("oauth", _)) => {
                app.forge_auth = Some(Step::ClientId {
                    host,
                    input: String::new(),
                });
            }
            Some(("cli", _)) => {
                app.forge_auth = None;
                app.mode = AppMode::Login;
                return Some(SendAction::ForgeCli { host });
            }
            _ => {
                if configured {
                    app.forge_auth = None;
                    app.mode = AppMode::Login;
                    return Some(SendAction::ForgeLogout { host });
                }
            }
        },
        (KeyCode::Enter, Some(Step::Host { input })) => {
            let host = input.trim().to_string();
            if !host.is_empty() {
                app.forge_auth = Some(Step::PickMode {
                    host,
                    selected: 0,
                    configured: false,
                });
            }
        }
        (KeyCode::Enter, Some(Step::Token { host, input })) => {
            let token = input.trim().to_string();
            if !token.is_empty() {
                app.forge_auth = None;
                app.mode = AppMode::Login;
                return Some(SendAction::ForgeToken { host, token });
            }
        }
        (KeyCode::Enter, Some(Step::ClientId { host, input })) => {
            app.forge_auth = None;
            app.mode = AppMode::Login;
            return Some(SendAction::ForgeOauth {
                host,
                client_id: input.trim().to_string(),
            });
        }
        (KeyCode::Backspace, Some(step)) => {
            app.forge_auth = Some(match step {
                Step::Host { mut input } => {
                    input.pop();
                    Step::Host { input }
                }
                Step::Token { host, mut input } => {
                    input.pop();
                    Step::Token { host, input }
                }
                Step::ClientId { host, mut input } => {
                    input.pop();
                    Step::ClientId { host, input }
                }
                step => step,
            });
        }
        (KeyCode::Char(c), Some(step)) => {
            app.forge_auth = Some(match step {
                Step::Host { mut input } => {
                    input.push(c);
                    Step::Host { input }
                }
                Step::Token { host, mut input } => {
                    input.push(c);
                    Step::Token { host, input }
                }
                Step::ClientId { host, mut input } => {
                    input.push(c);
                    Step::ClientId { host, input }
                }
                step => step,
            });
        }
        _ => {}
    }
    None
}

/// Key handling for the xAI Grok device-authorization screen.
pub fn handle_grok_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.grok_auth_status = None;
            app.mode = app.auth_return_mode();
        }
        KeyCode::Enter => {
            if let Some(GrokAuthStatus::WaitingForUser {
                user_code,
                verification_uri,
            }) = &app.grok_auth_status
            {
                return Some(SendAction::OpenGrokAuthUrl {
                    url: verification_uri.clone(),
                    code: user_code.clone(),
                });
            }
            if matches!(
                app.grok_auth_status,
                Some(GrokAuthStatus::Success | GrokAuthStatus::Failed(_))
            ) {
                app.grok_auth_status = None;
                app.mode = app.auth_return_mode();
            }
        }
        _ => {}
    }
    None
}

/// Key handling for the `OpenRouter` OAuth screen.
pub fn handle_openrouter_auth_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Esc => {
            app.openrouter_auth_status = None;
            app.mode = app.auth_return_mode();
        }
        KeyCode::Enter => match &mut app.openrouter_auth_status {
            Some(OpenrouterAuthStatus::WaitingForCallback { url }) => {
                return Some(SendAction::OpenOpenrouterAuthUrl { url: url.clone() });
            }
            Some(OpenrouterAuthStatus::ManualEntry { input, .. }) => {
                let input = input.trim().to_string();
                if !input.is_empty() {
                    return Some(SendAction::SubmitOpenrouterCode { input });
                }
            }
            Some(OpenrouterAuthStatus::Success | OpenrouterAuthStatus::Failed(_)) => {
                app.openrouter_auth_status = None;
                app.mode = app.auth_return_mode();
            }
            Some(OpenrouterAuthStatus::Working) | None => {}
        },
        KeyCode::Backspace => {
            if let Some(OpenrouterAuthStatus::ManualEntry { input, .. }) =
                &mut app.openrouter_auth_status
            {
                input.pop();
            }
        }
        KeyCode::Char(c) => {
            if let Some(OpenrouterAuthStatus::ManualEntry { input, .. }) =
                &mut app.openrouter_auth_status
            {
                input.push(c);
            }
        }
        _ => {}
    }
    None
}

pub fn handle_launch_grant_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    let grant = |app: &mut App, approved: bool| {
        let crate::state::AppMode::LaunchGrant(state) =
            std::mem::replace(&mut app.mode, crate::state::AppMode::Chat)
        else {
            unreachable!("the key was handled in the launch-grant sheet");
        };
        Some(SendAction::RespondLaunchGrant {
            dir: state.path,
            config_path: state.config_path,
            approved,
        })
    };
    match code {
        KeyCode::Char('y' | 'Y') => grant(app, true),
        KeyCode::Char('n' | 'N') => grant(app, false),
        KeyCode::Enter => match &app.mode {
            crate::state::AppMode::LaunchGrant(state) => grant(app, state.selected == 0),
            _ => None,
        },
        KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j') => {
            if let crate::state::AppMode::LaunchGrant(state) = &mut app.mode {
                state.selected = (state.selected + 1) % 2;
            }
            None
        }
        // Esc cancels the `/permission` sheet — a recorded decision must
        // not silently downgrade.
        KeyCode::Esc => {
            app.mode = crate::state::AppMode::Chat;
            None
        }
        _ => None,
    }
}

pub fn handle_workspace_confirm_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
            let mode = std::mem::replace(&mut app.mode, crate::state::AppMode::Chat);
            if let crate::state::AppMode::WorkspaceConfirm(state) = mode {
                app.track_workspace_dir(std::path::Path::new(&state.path));
                return Some(SendAction::RespondWorkspace {
                    request_id: state.request_id,
                    request: state.request,
                    approved: true,
                });
            }
        }
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            let mode = std::mem::replace(&mut app.mode, crate::state::AppMode::Chat);
            if let crate::state::AppMode::WorkspaceConfirm(state) = mode {
                return Some(SendAction::RespondWorkspace {
                    request_id: state.request_id,
                    request: state.request,
                    approved: false,
                });
            }
        }
        _ => {}
    }
    None
}

pub fn handle_quit_confirm_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Char('s' | 'S') => {
            app.mode = crate::state::AppMode::Chat;
            Some(SendAction::StopAgentAndQuit)
        }
        KeyCode::Enter | KeyCode::Char('l' | 'L') => {
            app.mode = crate::state::AppMode::Chat;
            Some(SendAction::Quit)
        }
        KeyCode::Esc => {
            let mode = std::mem::replace(&mut app.mode, crate::state::AppMode::Chat);
            if let crate::state::AppMode::QuitConfirm(state) = mode {
                app.mode = *state.return_to;
            }
            None
        }
        _ => None,
    }
}

pub fn handle_permission_confirm_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
            let mode = std::mem::replace(&mut app.mode, crate::state::AppMode::Chat);
            if let crate::state::AppMode::PermissionConfirm(state) = mode {
                return Some(SendAction::RespondPermission {
                    request_id: state.request_id,
                    approved: true,
                });
            }
        }
        KeyCode::Char('s' | 'S') | KeyCode::Tab => {
            if let crate::state::AppMode::PermissionConfirm(state) = &mut app.mode {
                state.show_script = !state.show_script;
            }
        }
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            let mode = std::mem::replace(&mut app.mode, crate::state::AppMode::Chat);
            if let crate::state::AppMode::PermissionConfirm(state) = mode {
                return Some(SendAction::RespondPermission {
                    request_id: state.request_id,
                    approved: false,
                });
            }
        }
        _ => {}
    }
    None
}

pub fn handle_mcp_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match app.mcp_add_mode {
        McpAddMode::None => match code {
            KeyCode::Esc => {
                app.mode = crate::state::AppMode::Chat;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if app.mcp_selected > 0 {
                    app.mcp_selected -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.mcp_selected + 1 < app.mcp_servers.len() {
                    app.mcp_selected += 1;
                }
            }
            KeyCode::Char('a') => {
                app.mcp_add_mode = McpAddMode::Name;
                app.mcp_add_name.clear();
                app.mcp_add_command.clear();
            }
            KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                if let Some(server) = app.mcp_servers.get(app.mcp_selected) {
                    let name = server.name.clone();
                    return Some(SendAction::McpRemove { name });
                }
            }
            KeyCode::Char('r') => {
                if let Some(server) = app.mcp_servers.get(app.mcp_selected) {
                    let name = server.name.clone();
                    return Some(SendAction::McpReconnect { name });
                }
            }
            _ => {}
        },
        McpAddMode::Name => match code {
            KeyCode::Esc => {
                app.mcp_add_mode = McpAddMode::None;
            }
            KeyCode::Enter => {
                if !app.mcp_add_name.is_empty() {
                    app.mcp_add_mode = McpAddMode::Command;
                }
            }
            KeyCode::Backspace => {
                app.mcp_add_name.pop();
            }
            KeyCode::Char(c) if (c.is_alphanumeric() || c == '-' || c == '_') => {
                app.mcp_add_name.push(c);
            }
            _ => {}
        },
        McpAddMode::Command => match code {
            KeyCode::Esc => {
                app.mcp_add_mode = McpAddMode::Name;
            }
            KeyCode::Enter => {
                let command_line = app.mcp_add_command.trim();
                if !command_line.is_empty() {
                    match shell_words::split(command_line) {
                        Ok(parts) => {
                            if let Some((command, args)) = parts.split_first() {
                                let name = std::mem::take(&mut app.mcp_add_name);
                                let command_str = command.clone();
                                let args_vec = args.to_vec();
                                app.mcp_add_mode = McpAddMode::None;
                                app.mcp_add_command.clear();
                                return Some(SendAction::McpAdd {
                                    name,
                                    command: command_str,
                                    args: args_vec,
                                });
                            }
                        }
                        Err(error) => {
                            let mut message = String::from("Invalid MCP command line: ");
                            message.push_str(error.to_string().as_str());
                            app.set_status(message);
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                app.mcp_add_command.pop();
            }
            KeyCode::Char(c) => {
                app.mcp_add_command.push(c);
            }
            _ => {}
        },
    }
    None
}

pub fn handle_ssh_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match app.ssh_add_mode {
        SshAddMode::None => match code {
            KeyCode::Esc => {
                app.mode = crate::state::AppMode::Chat;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if app.ssh_selected > 0 {
                    app.ssh_selected -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.ssh_selected + 1 < app.config.ssh_servers.len() {
                    app.ssh_selected += 1;
                }
            }
            KeyCode::Char('a') => {
                app.ssh_add_mode = SshAddMode::Name;
                app.ssh_add_name.clear();
                app.ssh_add_target.clear();
            }
            KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                if let Some(server) = app.config.ssh_servers.get(app.ssh_selected) {
                    return Some(SendAction::SshRemove {
                        name: server.name.clone(),
                    });
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some(server) = app.config.ssh_servers.get(app.ssh_selected) {
                    return Some(SendAction::SshToggleAttachment {
                        name: server.name.clone(),
                    });
                }
            }
            _ => {}
        },
        SshAddMode::Name => match code {
            KeyCode::Esc => app.ssh_add_mode = SshAddMode::None,
            KeyCode::Enter => {
                if !app.ssh_add_name.is_empty() {
                    app.ssh_add_mode = SshAddMode::Target;
                }
            }
            KeyCode::Backspace => {
                app.ssh_add_name.pop();
            }
            KeyCode::Char(c) if (c.is_alphanumeric() || c == '-' || c == '_') => {
                app.ssh_add_name.push(c);
            }
            _ => {}
        },
        SshAddMode::Target => match code {
            KeyCode::Esc => app.ssh_add_mode = SshAddMode::Name,
            KeyCode::Enter => {
                let target = app.ssh_add_target.trim().to_string();
                let name = app.ssh_add_name.trim().to_string();
                if !name.is_empty() && !target.is_empty() && target.contains('@') {
                    app.ssh_add_mode = SshAddMode::None;
                    app.ssh_add_name.clear();
                    app.ssh_add_target.clear();
                    return Some(SendAction::SshAdd { name, target });
                }
            }
            KeyCode::Backspace => {
                app.ssh_add_target.pop();
            }
            KeyCode::Char(c) => {
                app.ssh_add_target.push(c);
            }
            _ => {}
        },
    }
    None
}

/// `/cloud`: `s` sets up Codespaces (asking for the GitHub account), `d`
/// removes it, `n` starts a new session entirely on a codespace of a
/// machine type picked from the catalog.
pub fn handle_cloud_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    if let Some((machines, selected)) = app.cloud_machines.as_mut() {
        match code {
            KeyCode::Esc => app.cloud_machines = None,
            KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(machines.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                let machine_type = machines.get(*selected)?.name.clone();
                app.cloud_machines = None;
                app.mode = crate::state::AppMode::Chat;
                return Some(SendAction::NewCloudSession(machine_type));
            }
            _ => {}
        }
        return None;
    }
    let set_up = app
        .current_profile()
        .is_some_and(|profile| profile.cloud.codespaces.is_some());
    match app.cloud_login.as_mut() {
        None => match code {
            KeyCode::Esc => app.mode = crate::state::AppMode::Chat,
            KeyCode::Char('s') => app.cloud_login = Some(String::new()),
            KeyCode::Char('n') if set_up => app.start_cloud_catalog(),
            KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace if set_up => {
                app.start_codespaces_removal();
            }
            _ => {}
        },
        Some(login) => match code {
            KeyCode::Esc => app.cloud_login = None,
            KeyCode::Enter => {
                let login = login.trim().to_owned();
                app.cloud_login = None;
                app.start_codespaces_setup((!login.is_empty()).then_some(login));
            }
            KeyCode::Backspace => {
                login.pop();
            }
            // A GitHub login is letters, digits and hyphens.
            KeyCode::Char(c) if c.is_ascii_alphanumeric() || c == '-' => login.push(c),
            _ => {}
        },
    }
    None
}

pub fn handle_skill_key(app: &mut App, code: KeyCode) -> Option<SendAction> {
    match app.skill_add_mode {
        SkillAddMode::None => match code {
            KeyCode::Esc => {
                if app.skill_search.is_empty() {
                    app.mode = crate::state::AppMode::Chat;
                } else {
                    app.skill_selected = 0;
                }
                app.skill_search.clear();
                app.skill_scroll = 0;
            }
            KeyCode::Up => {
                if app.skill_selected > 0 {
                    app.skill_selected -= 1;
                    if app.skill_selected < app.skill_scroll {
                        app.skill_scroll = app.skill_selected;
                    }
                }
            }
            KeyCode::Down => {
                let filtered_len = app.filtered_skills().len();
                if app.skill_selected + 1 < filtered_len {
                    app.skill_selected += 1;
                }
            }
            KeyCode::Backspace => {
                app.skill_search.pop();
                app.skill_selected = 0;
                app.skill_scroll = 0;
            }
            KeyCode::Char('a') if app.skill_search.is_empty() => {
                app.skill_add_mode = SkillAddMode::ForgeRepo;
                app.skill_repo_input.clear();
            }
            KeyCode::Char('d') if app.skill_search.is_empty() => {
                let filtered = app.filtered_skills();
                if let Some(skill) = filtered.get(app.skill_selected) {
                    let dir_name = skill.dir_name.clone();
                    return Some(SendAction::SkillDelete { dir_name });
                }
            }
            KeyCode::Delete => {
                let filtered = app.filtered_skills();
                if let Some(skill) = filtered.get(app.skill_selected) {
                    let dir_name = skill.dir_name.clone();
                    return Some(SendAction::SkillDelete { dir_name });
                }
            }
            KeyCode::Enter => {
                let filtered = app.filtered_skills();
                if filtered.get(app.skill_selected).is_some() {
                    app.mode = crate::state::AppMode::Chat;
                    app.skill_search.clear();
                    app.skill_scroll = 0;
                }
            }
            KeyCode::Char(c) => {
                app.skill_search.push(c);
                app.skill_selected = 0;
                app.skill_scroll = 0;
            }
            _ => {}
        },
        SkillAddMode::ForgeRepo => match code {
            KeyCode::Esc => {
                app.skill_add_mode = SkillAddMode::None;
                app.skill_repo_input.clear();
            }
            KeyCode::Enter => {
                if !app.skill_repo_input.is_empty() {
                    let input = std::mem::take(&mut app.skill_repo_input);
                    app.skill_add_mode = SkillAddMode::None;
                    return Some(SendAction::SkillInstall { repo: input });
                }
            }
            KeyCode::Backspace => {
                app.skill_repo_input.pop();
            }
            KeyCode::Char(c) if (c.is_alphanumeric() || c == '-' || c == '_' || c == '/') => {
                app.skill_repo_input.push(c);
            }
            _ => {}
        },
    }
    None
}
