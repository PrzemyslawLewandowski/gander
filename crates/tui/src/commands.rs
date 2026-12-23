/// Metadata for an interactive `/` slash command in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    /// Command token including leading `/`, e.g. `"/share"`.
    pub name: &'static str,
    /// Display usage string, e.g. `"/add <id> [alias]"`.
    pub usage: &'static str,
    /// Short one-line description shown in the matcher popup.
    pub description: &'static str,
    /// Whether the command expects an argument after a space.
    pub needs_arg: bool,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/to",
        usage: "/to [name|-]",
        description: "Open fuzzy contact switcher (or jump to name / previous '-')",
        needs_arg: false,
    },
    SlashCommand {
        name: "/unread",
        usage: "/unread",
        description: "Jump to next contact with incoming share or unread messages",
        needs_arg: false,
    },
    SlashCommand {
        name: "/share",
        usage: "/share",
        description: "Offer screen share to active contact, or stop/cancel share",
        needs_arg: false,
    },
    SlashCommand {
        name: "/view",
        usage: "/view [alias]",
        description: "Accept incoming screen share or reopen peer's screen viewer",
        needs_arg: false,
    },
    SlashCommand {
        name: "/decline",
        usage: "/decline [alias]",
        description: "Decline an incoming screen-share offer",
        needs_arg: false,
    },
    SlashCommand {
        name: "/stop",
        usage: "/stop",
        description: "Cancel outgoing share ring, stop sharing, or end peer's share",
        needs_arg: false,
    },
    SlashCommand {
        name: "/pick-screen",
        usage: "/pick-screen",
        description: "Clear saved screen selection and re-prompt picker",
        needs_arg: false,
    },
    SlashCommand {
        name: "/quality",
        usage: "/quality [low|auto|high]",
        description: "Adjust share bitrate quality (opens picker if omitted)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/fps",
        usage: "/fps [15|30|60|auto]",
        description: "Adjust share framerate (opens picker if omitted)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/theme",
        usage: "/theme [auto|nordic-dark|nordic-light|ansi|high-contrast]",
        description: "Switch color theme (opens live preview picker if omitted)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/settings",
        usage: "/settings",
        description: "Open interactive video & TUI settings",
        needs_arg: false,
    },
    SlashCommand {
        name: "/id",
        usage: "/id",
        description: "Show and copy your local EndpointId",
        needs_arg: false,
    },
    SlashCommand {
        name: "/add",
        usage: "/add [id] [alias]",
        description: "Add a contact by EndpointId and connect",
        needs_arg: false,
    },
    SlashCommand {
        name: "/invite",
        usage: "/invite [alias] [email]",
        description: "Create single-use invite (copies to clipboard; opens mailto: if email given)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/join",
        usage: "/join <gander://invite/...>",
        description: "Join a peer using a gander://invite/ URI",
        needs_arg: true,
    },
    SlashCommand {
        name: "/register-handler",
        usage: "/register-handler",
        description: "Register OS gander:// URI handler for clickable email invites",
        needs_arg: false,
    },
    SlashCommand {
        name: "/unregister-handler",
        usage: "/unregister-handler",
        description: "Unregister OS gander:// URI handler",
        needs_arg: false,
    },
    SlashCommand {
        name: "/name",
        usage: "/name [your_name|clear]",
        description: "View, set, or clear your advertised display name",
        needs_arg: false,
    },
    SlashCommand {
        name: "/rename",
        usage: "/rename [old] [new]",
        description: "Rename the active contact (or specify old and new alias)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/accept",
        usage: "/accept [alias]",
        description: "Accept a pending contact request (opens picker if multiple)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/reject",
        usage: "/reject",
        description: "Dismiss & mute a pending contact request for this session",
        needs_arg: false,
    },
    SlashCommand {
        name: "/block",
        usage: "/block [contact|id]",
        description: "Permanently block a contact or pending requester",
        needs_arg: false,
    },
    SlashCommand {
        name: "/unblock",
        usage: "/unblock [id]",
        description: "Remove a peer from the permanent blocklist",
        needs_arg: false,
    },
    SlashCommand {
        name: "/blocked",
        usage: "/blocked",
        description: "List permanently blocked peer IDs",
        needs_arg: false,
    },
    SlashCommand {
        name: "/remove",
        usage: "/remove [contact]",
        description: "Remove a contact (prompts to keep or delete chat history)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/copy",
        usage: "/copy",
        description: "Copy latest message (or URL within it) to clipboard",
        needs_arg: false,
    },
    SlashCommand {
        name: "/stats",
        usage: "/stats",
        description: "Show live video transport statistics",
        needs_arg: false,
    },
    SlashCommand {
        name: "/help",
        usage: "/help",
        description: "Show commands and keyboard shortcuts",
        needs_arg: false,
    },
    SlashCommand {
        name: "/quit",
        usage: "/quit",
        description: "Exit gander cleanly",
        needs_arg: false,
    },
];

/// Return matching slash commands when the user is typing a `/` command (before arguments).
///
/// Prefix matches come first, followed by substring matches, preserving declaration order within
/// each bucket. Returns an empty vector if `input` does not start with `/` or already has a space.
pub fn matching_commands(input: &str) -> Vec<&'static SlashCommand> {
    if !input.starts_with('/') || input.contains(char::is_whitespace) {
        return Vec::new();
    }

    let query = input.to_ascii_lowercase();
    let query_no_slash = &query[1..];

    if query_no_slash.is_empty() {
        return SLASH_COMMANDS.iter().collect();
    }

    let mut prefix_matches = Vec::new();
    let mut substr_matches = Vec::new();

    for cmd in SLASH_COMMANDS {
        let name_no_slash = &cmd.name[1..];
        if name_no_slash.starts_with(query_no_slash) {
            prefix_matches.push(cmd);
        } else if name_no_slash.contains(query_no_slash) {
            substr_matches.push(cmd);
        }
    }

    prefix_matches.extend(substr_matches);
    prefix_matches
}

/// Parsed command execution target when the user presses Enter on a `/` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand<'a> {
    To(&'a str),
    Unread,
    Share,
    View(&'a str),
    Decline(&'a str),
    Stop,
    PickScreen,
    Quality(&'a str),
    Fps(&'a str),
    Theme(&'a str),
    Settings,
    Id,
    Add(&'a str),
    Invite(&'a str),
    Join(&'a str),
    RegisterHandler,
    UnregisterHandler,
    Name(&'a str),
    Rename(&'a str),
    Accept(&'a str),
    Reject,
    Block(&'a str),
    Unblock(&'a str),
    Blocked,
    Remove(&'a str),
    Copy,
    Stats,
    Help,
    Quit,
    Unknown(&'a str),
}

pub fn parse_command(input: &str) -> Option<ParsedCommand<'_>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).unwrap_or("");

    let parsed = match cmd.to_ascii_lowercase().as_str() {
        "/to" => ParsedCommand::To(arg),
        "/unread" => ParsedCommand::Unread,
        "/share" => ParsedCommand::Share,
        "/view" => ParsedCommand::View(arg),
        "/decline" => ParsedCommand::Decline(arg),
        "/stop" => ParsedCommand::Stop,
        "/pick-screen" => ParsedCommand::PickScreen,
        "/quality" => ParsedCommand::Quality(arg),
        "/fps" => ParsedCommand::Fps(arg),
        "/theme" => ParsedCommand::Theme(arg),
        "/settings" => ParsedCommand::Settings,
        "/id" => ParsedCommand::Id,
        "/add" => ParsedCommand::Add(arg),
        "/invite" => ParsedCommand::Invite(arg),
        "/join" => ParsedCommand::Join(arg),
        "/register-handler" => ParsedCommand::RegisterHandler,
        "/unregister-handler" => ParsedCommand::UnregisterHandler,
        "/name" => ParsedCommand::Name(arg),
        "/rename" => ParsedCommand::Rename(arg),
        "/accept" => ParsedCommand::Accept(arg),
        "/reject" => ParsedCommand::Reject,
        "/block" => ParsedCommand::Block(arg),
        "/unblock" => ParsedCommand::Unblock(arg),
        "/blocked" => ParsedCommand::Blocked,
        "/remove" => ParsedCommand::Remove(arg),
        "/copy" => ParsedCommand::Copy,
        "/stats" => ParsedCommand::Stats,
        "/help" => ParsedCommand::Help,
        "/quit" | "/q" => ParsedCommand::Quit,
        _ => ParsedCommand::Unknown(cmd),
    };
    Some(parsed)
}
