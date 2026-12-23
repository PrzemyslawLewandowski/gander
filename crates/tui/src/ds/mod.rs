pub mod badge;
pub mod chrome;
pub mod confirm;
pub mod form;
pub mod list;
pub mod option_picker;
pub mod text_input;
pub mod theme;
pub mod toggle_list;

/// Uniform outcome returned by modal and control key handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOutcome<T> {
    /// Key was consumed; the control remains open.
    Consumed,
    /// User dismissed the control without committing (e.g. `Esc`).
    Cancelled,
    /// User committed a typed result.
    Submitted(T),
}
