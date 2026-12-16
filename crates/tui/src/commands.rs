/// Metadata for an interactive `/` slash command in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    /// Command token including leading `/`, e.g. `"/share"`.
    pub name: &'static str,
    /// Display usage string, e.g. `"/add-peer <id>"`.
    pub usage: &'static str,
    /// Short one-line description shown in the matcher popup.
    pub description: &'static str,
    /// Whether the command expects an argument after a space.
    pub needs_arg: bool,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/share",
        usage: "/share",
        description: "Start or stop screen sharing (takes over if viewing)",
        needs_arg: false,
    },
    SlashCommand {
        name: "/view",
        usage: "/view",
        description: "Reopen peer's shared screen viewer window",
        needs_arg: false,
    },
    SlashCommand {
        name: "/stop",
        usage: "/stop",
        description: "Stop sharing or end peer's screen share",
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
        usage: "/quality <low|auto|high>",
        description: "Adjust share bitrate quality (low, auto, high)",
        needs_arg: true,
    },
    SlashCommand {
        name: "/fps",
        usage: "/fps <15|30|60|auto>",
        description: "Adjust share framerate (e.g. 15, 30, 60, or auto)",
        needs_arg: true,
    },
    SlashCommand {
        name: "/id",
        usage: "/id",
        description: "Show your local EndpointId",
        needs_arg: false,
    },
    SlashCommand {
        name: "/add-peer",
        usage: "/add-peer <id>",
        description: "Save peer EndpointId to config.toml and connect",
        needs_arg: true,
    },
    SlashCommand {
        name: "/accept-peer",
        usage: "/accept-peer [id]",
        description: "Pair with incoming unauthorized peer and clear warning",
        needs_arg: false,
    },
    SlashCommand {
        name: "/reject-peer",
        usage: "/reject-peer",
        description: "Dismiss & ignore incoming unauthorized peer for this session",
        needs_arg: false,
    },
    SlashCommand {
        name: "/rejected-peers",
        usage: "/rejected-peers",
        description: "List rejected unauthorized peer IDs from this session",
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
    Share,
    View,
    Stop,
    PickScreen,
    Quality(&'a str),
    Fps(&'a str),
    Id,
    AddPeer(&'a str),
    AcceptPeer(&'a str),
    RejectPeer,
    RejectedPeers,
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
        "/share" => ParsedCommand::Share,
        "/view" => ParsedCommand::View,
        "/stop" => ParsedCommand::Stop,
        "/pick-screen" => ParsedCommand::PickScreen,
        "/quality" => ParsedCommand::Quality(arg),
        "/fps" => ParsedCommand::Fps(arg),
        "/id" => ParsedCommand::Id,
        "/add-peer" => ParsedCommand::AddPeer(arg),
        "/accept-peer" => ParsedCommand::AcceptPeer(arg),
        "/reject-peer" => ParsedCommand::RejectPeer,
        "/rejected-peers" => ParsedCommand::RejectedPeers,
        "/copy" => ParsedCommand::Copy,
        "/stats" => ParsedCommand::Stats,
        "/help" => ParsedCommand::Help,
        "/quit" | "/q" => ParsedCommand::Quit,
        _ => ParsedCommand::Unknown(cmd),
    };
    Some(parsed)
}
