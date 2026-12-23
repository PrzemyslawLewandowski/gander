# TUI Controls Design System

- **Status**: `Implemented`
- **Related Crates**: `gander-tui`, `gander-core`

## Problem / Challenge

Gander's TUI (`crates/tui`) has grown organically from a single-peer chat bar into a multi-contact messaging and screen-sharing interface with slash-command autocomplete, fuzzy contact picking, and confirmation dialogs. Currently:

1. **Inline styling scatter**: Every color, background, border character, and bold modifier is hardcoded inline across `crates/tui/src/ui.rs` (`Style::default().fg(Color::...)`). There is no centralized semantic palette or theme abstraction, making visual consistency hard to maintain and dark/light/high-contrast theming impossible.
2. **Duplicated modal chrome & selection logic**: `render_command_popup`, `render_contact_picker`, and `render_confirm_modal` in `crates/tui/src/ui.rs` independently compute bottom-anchored geometry inside the viewport, call `Clear`, draw horizontal rules, and restate selected/unselected row styles and `▸ ` markers.
3. **Duplicated text editing logic**: UTF-8 safe text input and cursor movement are implemented twice—once on `App` (`input`, `cursor` in `crates/tui/src/app.rs`) and again in `ContactPickerState` (`query`, `cursor`, `prev_char_boundary`/`next_char_boundary` in `crates/tui/src/modal.rs`).
4. **Ad-hoc modal architecture**: `ActiveModal` only supports `ContactPicker` and `Confirm`. Commands with discrete choices or structured fields (`/quality`, `/fps`, `/add`, `/invite`, `/rename`, `/name`, and persistent `[video]`/`[tui]` settings) still require memorizing and manually typing positional arguments, and adding new interactive controls requires duplicating layout, input, and key-routing boilerplate.

## Goals / Non-Goals

- **Goals**:
  - Establish a single **semantic design token & theme layer** (`Theme`, `ThemePreset`, `GlyphSet`) in `gander-tui` with zero inline raw `Color::*` calls in widget/screen renderers.
  - Extract a **reusable library of keyboard-first, bottom-anchored control primitives** (`TextInputState`, `ModalFrame`, `Badge`, `KeyHintsBar`, `SelectableList`, `FuzzyPicker`, `OptionPicker`, `ConfirmDialog`, `ToggleList`, `FormModal`) that cover both existing flows and new interactive commands.
  - Unify focus, navigation, hardware cursor placement, and responsive small-terminal behavior across all controls.
  - Keep **power-user slash commands** working unchanged when arguments are supplied directly (e.g., `/quality high`, `/fps 60`, `/add <id> alice`), while opening the appropriate bottom-anchored control when invoked without arguments.
  - Persist optional TUI theme/UI preferences under a backward-compatible `[tui]` section in `AppConfig` (`config.toml`).
- **Non-Goals**:
  - Native video viewer window overlays or mouse-driven GUI toolkits in `crates/video-worker` (separate concern; video viewer stays keyboard-driven `F`/`Esc` for now).
  - Adding heavy third-party TUI widget frameworks (stay on `ratatui` + `crossterm`).
  - Breaking wire protocol, IPC framing, or existing `config.toml` files.
  - Permanent sidebars or extra global key chords (preserve the `agy`-style discoverable `/` command UX).

## Implementation Decisions

- **Visual Direction**: `Chrome: card | Theme: nordic-dark | Badges: pill | Toggles: checkbox | Forms: inline | Hints: symbols`.
- **Interactive Preview Mode**: Skipped (`--ui-gallery` deferred); full headless `TestBackend` matrix covers all 4 theme presets (`NordicDark`, `NordicLight`, `Ansi`, `HighContrast`) and 3 viewport sizes (`120×40`, `80×24`, `50×14`).
- **Rollout Scope**: Phases 1–3 implemented together (`crates/tui/src/ds/`, `TuiConfig` in `gander-core`, refactored `ui.rs`/`modal.rs`/`app.rs`, and interactive modals for `/theme`, `/settings`, `/quality`, `/fps`, `/add`, `/rename`, `/invite`).

## Visual Direction (Selected)

Locked from interactive prototype comparison (`Chrome: card | Theme: nordic-dark | Badges: pill | Toggles: checkbox | Forms: inline | Hints: symbols`):

- **Modal Chrome (`card`)**: Bottom-anchored rounded floating cards (`╭─ Title ──╮` / `╰─ hints ─╯`) rendered over an elevated surface (`surface.overlay`) with intent-colored borders and subtle interior dividers. Automatically collapses side borders/margins on narrow or short terminals (`< 60 cols` or `< 14 rows`) so content never clips.
- **Default Theme (`nordic-dark`)**: Curated 24-bit RGB dark palette as default when `COLORTERM` advertises truecolor (`truecolor` / `24bit`), automatically falling back to `ansi` (16-color terminal-native) on basic terminals. Additional built-in presets: `nordic-light`, `ansi`, and `high-contrast`.
- **Badges (`pill`)**: Soft tinted pill badges with semantic foreground + dedicated pill background surface in truecolor themes (e.g., `P2P`, `SHARING`, `CALL`, `+2`, `? 1 req`). In 16-color `ansi` fallback mode, pills degrade gracefully to `[TEXT]` bracket styling using the same semantic foreground color so readability never suffers.
- **Toggles & Cycled Values (`checkbox`)**: Boolean rows render as `[x] Enabled` / `[ ] Disabled`; discrete cycled rows render as `< value >`.
- **Form Fields (`inline`)**: Compact single-line rows (`▸ Label         value`) with aligned label columns and full-row focus highlight inside the card—maximizing visible chat history while keeping clear focus contrast.
- **Key Hints (`symbols`)**: Compact symbol keycaps in the card footer (`↑↓`, `⏎`, `esc`, `tab`, `spc`) styled with `surface.input` keycap chips.

## Proposed Design

### 1. Module Structure (`crates/tui/src/ds/`)

Introduce a self-contained design system module under `crates/tui/src/ds/` (re-exported cleanly to `ui.rs`, `modal.rs`, and `app.rs`):

```text
crates/tui/src/ds/
├── mod.rs            # Public exports & shared ControlAction / EventResult types
├── theme.rs          # ThemePreset, Palette, SemanticStyles, GlyphSet, terminal capability detection
├── text_input.rs     # Unified UTF-8 TextInputState + TextInputWidget (with horizontal scroll)
├── chrome.rs         # ModalFrame (bottom-anchored layout, Clear, title/meta, footer KeyHintsBar)
├── badge.rs          # StatusDot, Badge / Pill, ConnectionBadge, MediaBadge
├── list.rs           # SelectableListState & SelectableListWidget (windowing, highlight, empty state)
├── picker.rs         # FuzzyPicker (ModalFrame + TextInput + SelectableList + fuzzy scoring)
├── option_picker.rs  # OptionPicker (single-select enum choices with active mark & descriptions)
├── confirm.rs        # ConfirmDialog (semantic intent: Info / Warn / Danger)
├── toggle_list.rs    # ToggleList (sectioned settings rows: Toggle, Cycle, Action)
└── form.rs           # FormModal (multi-field Tab focus, per-field TextInput/Cycle, inline validation)
```

Existing domain-specific wiring stays thin: `crates/tui/src/modal.rs` maps Gander domain actions (`PickerPurpose`, `ConfirmAction`, `/quality`, `/fps`, `/settings`, `/add`, `/invite`) onto these generic primitives rather than implementing layout or text-editing mechanics itself.

### 2. Semantic Theme & Token Layer (`ds/theme.rs`)

Replace all raw `Color::*` and ad-hoc `Style::default()` calls with semantic tokens grouped by role:

- **`ThemePreset`**:
  - `NordicDark` *(default on truecolor terminals)* — curated low-glare dark RGB palette:
    - Surfaces: `base #111318`, `bar #161922`, `overlay #191D26`, `input #222736`, `selected #2B354B`
    - Text: `primary #EDF1F7`, `secondary #A6B0C3`, `muted #677289`
    - Borders: `subtle #31384A`, `focus #63B3ED`
    - Intents: `accent #63B3ED`, `ok #4ADE80`, `warn #FBBF24`, `media #C084FC`, `danger #F87171`
    - Pill backgrounds: soft dark tints blended against `overlay` (e.g., `ok #1B3329`, `warn #352D19`, `media #2D213B`, `danger #361E23`, `accent #1C2E42`)
  - `NordicLight` — high-readability light RGB palette (`base #F8F9FB`, `overlay #FFFFFF`, `selected #DCE8FF`, `accent #2563EB`, `ok #16A34A`, `warn #D97706`, `media #9333EA`, `danger #DC2626`).
  - `Ansi` *(automatic fallback when `COLORTERM` is unset/non-truecolor)* — 16-color terminal-native palette respecting the host terminal theme; pills degrade cleanly to semantic `[TAG]` text.
  - `HighContrast` — WCAG-oriented high-contrast colors with bold focus indicators.
- **`Palette` semantic roles**:
  - **Surfaces**: `base`, `bar`, `overlay`, `input`, `selected`
  - **Text**: `primary`, `secondary`, `muted`, `inverse`
  - **Borders / Rules**: `subtle`, `focus`, `divider`
  - **Intents**:
    - `accent` (navigation, prompts, active selection)
    - `ok` (direct P2P, peer identity, ack `✓`, enabled state)
    - `warn` (relay path, outbox/unread/pending, caution confirmations)
    - `media` (active screen share, incoming call, video controls)
    - `danger` (errors, blocked peers, destructive confirmations)
- **`GlyphSet`**:
  - Centralizes all UI glyphs (`cursor_active`, `dot_online`, `dot_offline`, `ack_ok`, `ack_pending`, `rule_h`, `rail_v`, `toggle_on`, `toggle_off`, `radio_on`, `radio_off`, `chevron_l`, `chevron_r`) with an ASCII-safe fallback mode if needed.
- **Persistence (`gander-core/src/config.rs`)**:
  - Add an optional `#[serde(default)] pub tui: TuiConfig` section to `AppConfig`:
    ```rust
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(default, deny_unknown_fields)]
    pub struct TuiConfig {
        pub theme: ThemeName,        // "auto" (default: nordic-dark w/ ansi fallback) | "nordic-dark" | "nordic-light" | "ansi" | "high-contrast"
        pub show_live_bitrate: bool, // optional 1s kbps readout in top status bar while sharing/viewing
    }
    ```
  - Existing `config.toml` files without `[tui]` continue to deserialize cleanly (non-breaking).

### 3. Unified Text Input Engine (`ds/text_input.rs`)

One `TextInputState` struct replaces both `App::{input, cursor}` and `ContactPickerState::{query, cursor}`:

- **State**: `value: String`, `cursor: usize` (guaranteed UTF-8 char boundary), `placeholder: String`, `scroll_x: usize` (display-column offset for inputs wider than the viewport).
- **Operations**: `insert_char`, `backspace`, `delete`, `delete_word_back` (`Ctrl+W`), `clear` (`Ctrl+U`), `move_left`, `move_right`, `move_word_left`, `move_word_right`, `move_home`, `move_end`, `set_value`.
- **Rendering**: Computes display width properly (using `unicode-width` or char width helper), clips/scrolls smoothly when longer than `area.width`, renders placeholder in `text.muted` when empty, and returns the exact `(x, y)` hardware cursor position when focused.

### 4. Bottom-Anchored Modal Shell (`ds/chrome.rs`)

All interactive popups and modals render through a single `ModalFrame` using the **rounded card** chrome:

- **Anchor geometry**: Positioned at the bottom of the chat viewport (`chunks[1]`), directly above the separator + input line, with 1-cell horizontal inset (`╭─ Title ──╮` / `╰─ hints ─╯`), never obscuring the top status bar or main prompt.
- **Intent border & title**: Carries a `ModalIntent` (`Navigation`, `Media`, `Caution`, `Danger`) that sets the rounded border, header title, and active row marker color (`▸`).
- **Structure**:
  1. Top border / header: `╭─ <Title> ────── <meta> ─╮` (e.g., `[2/5]` or `current: auto`).
  2. Body area: elevated `surface.overlay` fill, clamped to available viewport height (default max visible list rows `10`, shrinking cleanly on short terminals).
  3. Bottom border / footer: `KeyHintsBar` rendering symbol keycap chips (`↑↓`, `⏎`, `esc`, `tab`, `spc`) with graceful right-truncation on narrow terminals.
- **Responsive degradation**: When terminal width `< 60` columns or height `< 14` rows, horizontal inset and left/right card borders collapse automatically to full-width top/bottom rules so content stays legible without clipping or panics.

### 5. Control Primitive Catalog

| Primitive | Purpose | Key Interactions | Gander Consumers |
| --- | --- | --- | --- |
| **`Badge` / `StatusDot`** | Consistent connection, media, unread, outbox, and role indicators | Display-only | Status bar, `FuzzyPicker` rows |
| **`KeyHintsBar`** | Consistent modal footer legend | Display-only | All modals & popups |
| **`SelectableList<T>`** | Scrollable list with active highlight, windowing, and empty state | `↑`/`↓`, `PgUp`/`PgDn`, `Home`/`End` | Slash popup, `FuzzyPicker`, `OptionPicker`, `ConfirmDialog`, `ToggleList` |
| **`FuzzyPicker<T>`** | Live-filtered searchable list with score-ordered results | Type to filter, `↑`/`↓`, `Enter`, `Esc` | `/to`, `/accept`, `/reject`, `/remove`, `/unblock`, `/block`, `/view`, `/decline` |
| **`OptionPicker<T>`** | Discrete single-choice selector with active-value mark and per-option description | `↑`/`↓`, `Enter`, `Esc` | `/quality`, `/fps`, `/theme`, future `/codec` |
| **`ConfirmDialog`** | Explicit multi-option confirmation with intent-colored chrome and detail text | `↑`/`↓`, `Enter`, `Esc` | `/remove` (keep vs delete history), `/accept`, `/join` (invite redemption) |
| **`ToggleList`** | Sectioned settings sheet supporting `Toggle(bool)`, `Cycle(enum/int)`, and `Action` rows | `↑`/`↓`, `Space`/`←`/`→`, `Enter`, `Esc` | `/settings` (`[video]` & `[tui]` config) |
| **`FormModal`** | Multi-field input sheet with required/optional fields and inline validation error banner | `Tab`/`Shift+Tab`, text editing, `Enter` (next field or submit), `Esc` | `/add`, `/invite`, `/rename`, `/name` |
| **`Toast` / `Separator`** | Full-width rule with transient right-aligned status notification | Auto-expiring | Copy confirmations, settings saved, theme switched |

### 6. Unified Keyboard & Focus Contract

Every modal control implements a uniform event-handling pattern:

```rust
pub enum ControlOutcome<T> {
    /// Key consumed; modal remains open.
    Consumed,
    /// User dismissed the modal (Esc).
    Cancelled,
    /// User committed a typed result.
    Submitted(T),
}
```

- **Global invariants** (enforced in `App::handle_key_event` before modal dispatch):
  - `Ctrl+C` and `Ctrl+Q` always exit cleanly.
  - Hardware cursor is shown *only* in the single active `TextInputState` (main input bar when no modal is open; filter box in `FuzzyPicker`; active text field in `FormModal`; hidden in list-only modals like `OptionPicker`, `ConfirmDialog`, `ToggleList`).
- **Standard modal bindings**:
  - `Esc`: cancel/close modal without applying uncommitted form changes.
  - `↑` / `↓`: move row selection (wrapping or clamping consistently across all list controls).
  - `Tab` / `Shift+Tab`: move focus between fields in `FormModal` (or autocomplete in main input).
  - `Space` / `←` / `→`: toggle boolean or cycle enum value in `ToggleList`.
  - `Enter`: commit selection, advance to next required field, or submit form.

### 7. Progressive Disclosure for Slash Commands

Existing direct-argument commands remain fast and scriptable; omitting arguments opens the corresponding control:

- `/quality` (no arg) → opens `OptionPicker` (`low`, `auto`, `high`) showing estimated bitrate for current capture/path; `/quality high` applies immediately.
- `/fps` (no arg) → opens `OptionPicker` (`auto`, `15`, `30`, `60`, `120`); `/fps 60` applies immediately.
- `/theme` (no arg) → opens `OptionPicker` (`auto`, `ansi`, `dark`, `light`, `high-contrast`) with live preview as the selection moves; `/theme dark` applies immediately.
- `/settings` → opens `ToggleList` editing `[video]` and `[tui]` preferences and saving via `AppConfig::save`.
- `/add` (no arg) → opens `FormModal` (`Endpoint ID` required + `Alias` optional) with inline `EndpointId` validation.
- `/invite` (no arg) → optional `FormModal` (`Alias`, `Email`) or quick-generate option.
- `/rename` (no arg) → opens `FormModal` pre-populated with active contact's alias.

### 8. Phased Implementation Plan

1. **Phase 1 — Foundation & Zero-Regression Refactor**:
   - Add `ds/theme.rs`, `ds/text_input.rs`, `ds/chrome.rs`, `ds/badge.rs`, `ds/list.rs`, `ds/picker.rs`, `ds/confirm.rs`.
   - Migrate `App` main input, `render_status_bar`, `render_viewport`, `render_separator`, `render_command_popup`, `ContactPicker`, and `ConfirmDialog` onto the design system.
   - Zero behavioral regressions; all existing TUI tests pass.
2. **Phase 2 — Theme Persistence & `OptionPicker`**:
   - Add `TuiConfig` to `gander-core/src/config.rs`.
   - Implement `ds/option_picker.rs` and wire `/quality`, `/fps`, and `/theme` (with live preview while navigating `/theme`).
3. **Phase 3 — `ToggleList` & `FormModal`**:
   - Implement `ds/toggle_list.rs` and `ds/form.rs`.
   - Wire `/settings`, `/add` (no-arg), and `/rename` (no-arg) (and `/invite` if desired).
4. **Phase 4 — Gallery Mode & Docs**:
   - Optionally add `--ui-gallery` showcase mode.
   - Update `PLAN.md` and mark this spec `Implemented`.

## Verification

- **Unit tests**:
  - `TextInputState`: ASCII + multi-byte UTF-8 insertion/deletion, cursor clamping, word navigation, `Ctrl+U`/`Ctrl+W`, horizontal scroll offset math.
  - Every control state machine (`SelectableList`, `FuzzyPicker`, `OptionPicker`, `ConfirmDialog`, `ToggleList`, `FormModal`): key handling, wrapping/clamping, validation errors, `ControlOutcome::Submitted`/`Cancelled`.
  - `ThemePreset` resolution and `AppConfig` round-trip serialization with and without `[tui]` (backward compatibility).
- **Headless render tests (`ratatui::backend::TestBackend`)**:
  - Render main shell + every modal across at least 3 terminal geometries (`120×40`, `80×24`, `50×14`) and across `Ansi`, `Dark`, `Light`, and `HighContrast` themes to verify zero panics, clean truncation, and correct style/cursor placement.
- **Regression & lint checks**:
  - `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
- **Manual terminal check**:
  - Inspect rendered controls in a real truecolor terminal (dark & light backgrounds) and `TERM=xterm` (16-color) to verify contrast and legibility.
