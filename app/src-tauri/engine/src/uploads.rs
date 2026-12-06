//! Why uploads wait, in words the window can show.
//!
//! Uploads can be held up without anything being wrong with the network:
//! the server no longer accepts this device, for one. The status carries
//! one typed reason ([`UploadWait`]) and the sentence that goes with it,
//! so the window never has to guess from an error string.

use serde::{Deserialize, Serialize};

/// Why nothing is being uploaded although there is a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadWait {
    /// The server does not accept the device token (401), or the token is
    /// missing from the credential store: the device has to be enrolled
    /// again. Recording continues on this PC meanwhile.
    NeedsEnrollment,
}

impl UploadWait {
    /// Stable code, also used for the `error` event.
    pub fn code(self) -> &'static str {
        match self {
            Self::NeedsEnrollment => "needs_enrollment",
        }
    }

    /// One or two sentences: what is the matter and what to do.
    pub fn message(self) -> &'static str {
        match self {
            Self::NeedsEnrollment => {
                "This device needs to be enrolled again: the server no longer accepts it. Recordings stay on this PC and are uploaded after the device is enrolled again."
            }
        }
    }
}

/// The uploads part of the status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadsStatus {
    /// Why uploads wait, while they do.
    pub waiting: Option<UploadWait>,
    /// The sentence that goes with `waiting`.
    pub message: Option<String>,
    /// The device has to be enrolled again before anything is uploaded.
    pub needs_enrollment: bool,
    /// Sessions the server refuses for this device (for example sessions
    /// it holds under an earlier enrollment). Their segments stay on this
    /// PC and are offered again every hour.
    pub refused_sessions: u32,
}

/// What the engine knows that decides whether uploads wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadFacts {
    /// The server answered that it does not accept the device token, or
    /// there is an enrollment without a token.
    pub token_refused: bool,
}

/// The one reason shown, if uploads wait.
pub fn waiting(facts: UploadFacts) -> Option<UploadWait> {
    facts.token_refused.then_some(UploadWait::NeedsEnrollment)
}

impl UploadsStatus {
    pub fn of(facts: UploadFacts, refused_sessions: u32) -> Self {
        let waiting = waiting(facts);
        Self {
            waiting,
            message: waiting.map(|w| w.message().to_string()),
            needs_enrollment: waiting == Some(UploadWait::NeedsEnrollment),
            refused_sessions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_token_asks_for_enrollment_and_nothing_else_does() {
        assert_eq!(waiting(UploadFacts::default()), None);
        let st = UploadsStatus::of(UploadFacts::default(), 0);
        assert_eq!(st, UploadsStatus::default());

        let st = UploadsStatus::of(
            UploadFacts {
                token_refused: true,
            },
            2,
        );
        assert_eq!(st.waiting, Some(UploadWait::NeedsEnrollment));
        assert!(st.needs_enrollment);
        assert!(st
            .message
            .as_deref()
            .unwrap()
            .starts_with("This device needs to be enrolled again"));
        assert_eq!(st.refused_sessions, 2);
        assert_eq!(UploadWait::NeedsEnrollment.code(), "needs_enrollment");
        assert_eq!(
            serde_json::to_string(&UploadWait::NeedsEnrollment).unwrap(),
            "\"needs_enrollment\""
        );
    }
}
