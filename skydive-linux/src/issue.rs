//! What went wrong, as the composer says it: macOS's `ComposerIssue`
//! cases this client can meet, with macOS's titles and buttons.
//!
//! An issue has a title, an optional detail line (where Linux says what
//! macOS cannot: the portal's refusal, the server's message), the unsent
//! text it keeps for Try Again, and can be dismissed.

/// The cases, macOS's names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    ModelBusy,
    SignIn,
    AccessDenied,
    CredentialsUnavailable,
    AccountChanged,
    NetworkRequirements,
    ScreenCaptureDenied,
    CaptureFailed,
    /// Linux: the desktop shared the screen without pointer and keyboard
    /// (macOS's Accessibility permission, in the portal's words).
    RemoteInteraction,
    /// Linux: the pointer and keyboard did not come up.
    InputFailed,
    ModelUnavailable,
    ServiceUnavailable,
    ConnectionFailed,
    Disconnected,
    ConversationEnded,
    TaskNotStarted,
    RequestTooLong,
    SafetyBlocked,
    CredentialsNotRenewed,
    /// Usage: out of it until a time, or the limit reached.
    OutOfUsage,
    /// A lost session could not continue its conversation.
    HistoryUnavailable,
}

/// A button of an issue: macOS's labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    CheckAccess,
    TryDefault,
    TryAgain,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::CheckAccess => "Check Access",
            Action::TryDefault => "Try Default",
            Action::TryAgain => "Try Again",
        }
    }
}

impl Kind {
    /// macOS's title, word for word.
    pub fn title(self) -> &'static str {
        match self {
            Kind::ModelBusy => "Model is busy",
            Kind::SignIn => "Sign in to ChatGPT to continue",
            Kind::AccessDenied => "This account doesn’t have Skydive access",
            Kind::CredentialsUnavailable => "Couldn’t read your ChatGPT account",
            Kind::AccountChanged => "Your ChatGPT account changed",
            Kind::NetworkRequirements => "Codex network requirements block Skydive",
            Kind::ScreenCaptureDenied => "Screen capture was blocked",
            Kind::CaptureFailed => "Couldn’t capture your screen",
            Kind::RemoteInteraction => "Allow remote interaction to control your desktop",
            Kind::InputFailed => "Couldn’t control the pointer and keyboard",
            Kind::ModelUnavailable => "This Skydive model is unavailable",
            Kind::ServiceUnavailable => "Skydive is unavailable",
            Kind::ConnectionFailed => "Couldn’t connect to Skydive",
            Kind::Disconnected => "Connection lost",
            Kind::ConversationEnded => "The conversation ended",
            Kind::TaskNotStarted => "Couldn’t start the task",
            Kind::RequestTooLong => "Shorten your request to send it",
            Kind::SafetyBlocked => "Action blocked by auto-review",
            Kind::CredentialsNotRenewed => "Couldn’t renew your ChatGPT credentials",
            Kind::OutOfUsage => "Out of usage",
            Kind::HistoryUnavailable => "Couldn’t restore the conversation",
        }
    }

    /// The buttons that go with it.
    pub fn actions(self) -> &'static [Action] {
        match self {
            Kind::AccessDenied => &[Action::CheckAccess],
            Kind::ModelUnavailable => &[Action::TryDefault],
            Kind::ModelBusy
            | Kind::CredentialsUnavailable
            | Kind::AccountChanged
            | Kind::ScreenCaptureDenied
            | Kind::CaptureFailed
            | Kind::RemoteInteraction
            | Kind::InputFailed
            | Kind::ServiceUnavailable
            | Kind::ConnectionFailed
            | Kind::Disconnected
            | Kind::ConversationEnded
            | Kind::TaskNotStarted
            | Kind::CredentialsNotRenewed
            | Kind::HistoryUnavailable => &[Action::TryAgain],
            Kind::SignIn
            | Kind::NetworkRequirements
            | Kind::RequestTooLong
            | Kind::SafetyBlocked
            | Kind::OutOfUsage => &[],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub kind: Kind,
    /// The words on the pill: the kind's title.
    pub title: String,
    /// More words under the title.
    pub detail: Option<String>,
    /// What the user had typed and did not get through: Try Again sends it.
    pub unsent: Option<String>,
}

impl Issue {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            title: kind.title().to_string(),
            detail: None,
            unsent: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        self.detail = (!detail.trim().is_empty()).then_some(detail);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_detail_is_no_detail() {
        // The session passes an empty detail where macOS has none (a
        // closed channel, a server's plain close): the pill shows no
        // empty line.
        assert_eq!(Issue::new(Kind::ConnectionFailed).detail("  ").detail, None);
        assert_eq!(
            Issue::new(Kind::ConnectionFailed).detail("Why.").detail,
            Some("Why.".into())
        );
    }
}
