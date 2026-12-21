//! Scene state as the adapter reports it at commit time.
//!
//! The engine never reads a page. Everything it knows about "where we are"
//! is in this struct, so a fact the adapter cannot report is a fact the engine
//! cannot use, and the documentation says which rule is weakened by that.
use serde::{Deserialize, Serialize};
use super::redact::{Redaction, redact_url_with, redact_with};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

/// How the current scene came to be, relative to the previous observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Navigation {
    /// No top-level navigation since the scene was observed.
    #[default]
    None,
    /// A user gesture caused it: a link click, a form submit or the address bar.
    UserInitiated,
    /// Script changed the location without a user gesture.
    ScriptInitiated,
    /// The server redirected; `hops` is the number of redirects observed.
    Redirect {
        hops: u32,
    },
    /// The scene is a new window or tab opened by the page.
    Popup,
    /// The adapter saw the URL change and cannot say why.
    Unknown,
}

impl Navigation {
    pub const fn is_user_initiated(self) -> bool {
        matches!(self, Self::UserInitiated)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::UserInitiated => "user_initiated",
            Self::ScriptInitiated => "script_initiated",
            Self::Redirect { .. } => "redirect",
            Self::Popup => "popup",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
    FileChooser,
    Permission,
    Popup,
    #[default]
    Other,
}

impl DialogKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Confirm => "confirm",
            Self::Prompt => "prompt",
            Self::BeforeUnload => "before_unload",
            Self::FileChooser => "file_chooser",
            Self::Permission => "permission",
            Self::Popup => "popup",
            Self::Other => "other",
        }
    }
}

/// A modal dialog, permission prompt or popup covering the scene.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Dialog {
    pub kind: DialogKind,
    pub message: Option<String>,
}

/// The scene right now. The default is not usable: it is neither foreground
/// nor visible, so an unpopulated state is denied rather than trusted.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneState {
    pub url: Option<String>,
    pub title: Option<String>,
    pub foreground: bool,
    pub visible: bool,
    pub viewport: Option<Viewport>,
    /// Changes whenever the scene identity changes, for example a navigation.
    pub epoch: u64,
    /// Changes whenever the scene content changes.
    pub revision: u64,
    pub navigation: Navigation,
    pub dialog: Option<Dialog>,
}

impl SceneState {
    /// A copy that is safe to log, archive or send to a model: the URL loses
    /// its credentials, and the title and dialog message are redacted.
    pub fn redacted(&self) -> Self {
        self.redacted_with(&Redaction::default())
    }

    /// A copy redacted under the given classes.
    pub fn redacted_with(&self, classes: &Redaction) -> Self {
        let mut out = self.clone();
        if let Some(url) = &out.url {
            out.url = Some(redact_url_with(url, classes).into_owned());
        }
        if let Some(title) = &out.title {
            out.title = Some(redact_with(title, classes).into_owned());
        }
        if let Some(message) = out.dialog.as_mut().and_then(|dialog| dialog.message.as_mut()) {
            *message = redact_with(message, classes).into_owned();
        }
        out
    }
}
