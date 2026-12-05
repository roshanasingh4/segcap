//! Capture-time redaction: the rules a user sets and how a foreground
//! window is judged by them. Platform neutral; the recorder's Windows code
//! only collects the facts (`WindowInfo`) and applies the verdict.
//!
//! What is redacted, when, and what is not, is described for users in
//! `docs/privacy.md`. The short version:
//!
//! - a rule names an application by the file name of its executable
//!   (case-insensitive, `.exe` optional, `*` matches any run of
//!   characters) and optionally a piece of text its window title must
//!   contain (case-insensitive, `*` allowed);
//! - the blocklist always applies;
//! - with `allow_only` set, an application that is not on the allow list
//!   is treated like a blocked one;
//! - a window whose application cannot be named is treated as blocked.
//!   Nothing is recorded in the clear on a guess.

use serde::{Deserialize, Serialize};

/// What replaces an application name or a window title that is redacted.
pub const REDACTED_LABEL: &str = "[redacted]";

/// Most rules in one list.
pub const MAX_RULES: usize = 200;
/// Longest executable pattern, in characters.
pub const MAX_EXE_CHARS: usize = 260;
/// Longest title pattern, in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// One application, optionally narrowed to some of its windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRule {
    /// File name of the executable, for example `1Password.exe`.
    pub exe: String,
    /// Text the window title must contain. Empty: every window of the
    /// application.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
}

impl AppRule {
    pub fn app(exe: &str) -> Self {
        Self {
            exe: exe.to_string(),
            title: String::new(),
        }
    }

    pub fn window(exe: &str, title: &str) -> Self {
        Self {
            exe: exe.to_string(),
            title: title.to_string(),
        }
    }

    /// A rule written on one line: `program.exe`, or `program.exe:text`
    /// for only the windows whose title contains `text`. (A file name
    /// cannot contain a colon, so the first one separates the two.)
    pub fn parse(line: &str) -> Self {
        match line.split_once(':') {
            Some((exe, title)) => Self::window(exe.trim(), title.trim()),
            None => Self::app(line.trim()),
        }
    }

    /// Does the rule name this window?
    pub fn matches(&self, window: &WindowInfo<'_>) -> bool {
        let exe = window.exe.trim().to_lowercase();
        if exe.is_empty() {
            return false;
        }
        let pattern = self.exe.trim().to_lowercase();
        if pattern.is_empty() {
            return false;
        }
        let exe_matches = glob(&pattern, &exe)
            || (!pattern.ends_with(".exe") && glob(&format!("{pattern}.exe"), &exe));
        if !exe_matches {
            return false;
        }
        let title = self.title.trim().to_lowercase();
        title.is_empty() || glob(&format!("*{title}*"), &window.title.to_lowercase())
    }

    fn validate(&self) -> Result<(), String> {
        let exe = self.exe.trim();
        if exe.is_empty() {
            return Err("Enter the program's file name, for example notepad.exe.".into());
        }
        if exe.chars().count() > MAX_EXE_CHARS {
            return Err(format!(
                "A program name can have at most {MAX_EXE_CHARS} characters."
            ));
        }
        if exe.contains(['\\', '/', ':']) {
            return Err(format!(
                "Enter only the file name of the program, not a path: {exe}"
            ));
        }
        if exe.chars().all(|c| c == '*' || c == '.') {
            return Err("A program name cannot be only a wildcard.".into());
        }
        if self.title.chars().count() > MAX_TITLE_CHARS {
            return Err(format!(
                "A window title pattern can have at most {MAX_TITLE_CHARS} characters."
            ));
        }
        if exe.chars().chain(self.title.chars()).any(char::is_control) {
            return Err("Rules cannot contain control characters.".into());
        }
        Ok(())
    }
}

/// `pattern` against the whole of `text`; `*` matches any run of
/// characters, everything else itself. Both are expected in one letter
/// case already.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // Where the last `*` was, and how much of the text it has taken.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// The redaction rules of one recorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactionRules {
    /// Applications that are never recorded in the clear.
    pub blocklist: Vec<AppRule>,
    /// Record only the applications on `allowlist` in the clear.
    pub allow_only: bool,
    pub allowlist: Vec<AppRule>,
}

impl Default for RedactionRules {
    /// The built-in blocklist, and no allow list.
    fn default() -> Self {
        Self {
            blocklist: default_blocklist(),
            allow_only: false,
            allowlist: Vec::new(),
        }
    }
}

/// Password managers that run as a program of their own, the Windows
/// sign-in prompt, and private browser windows where the window title
/// says so (Edge and Firefox in English; see `docs/privacy.md` for what
/// this cannot see).
pub fn default_blocklist() -> Vec<AppRule> {
    let mut list: Vec<AppRule> = [
        "1Password.exe",
        "Bitwarden.exe",
        "Dashlane.exe",
        "Enpass.exe",
        "KeePass.exe",
        "KeePassXC.exe",
        "keeperpasswordmanager.exe",
        "LastPass.exe",
        "NordPass.exe",
        "Proton Pass.exe",
        "RoboForm.exe",
        "CredentialUIBroker.exe",
    ]
    .into_iter()
    .map(AppRule::app)
    .collect();
    list.push(AppRule::window("msedge.exe", "[InPrivate]"));
    list.push(AppRule::window("firefox.exe", "Private Browsing"));
    list
}

/// What the recorder knows about the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowInfo<'a> {
    /// File name of the owning process's executable; empty when it could
    /// not be read.
    pub exe: &'a str,
    pub title: &'a str,
}

/// Why something is redacted. Written into `redaction_started` and
/// `redaction_ended` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionReason {
    /// The keyboard focus is in a password field.
    PasswordField,
    /// The foreground application is on the blocklist.
    BlockedApp,
    /// Allow-list mode is on and the foreground application is not listed.
    NotAllowedApp,
    /// The workstation is locked, or a secure desktop (a UAC prompt,
    /// Ctrl+Alt+Del) has the input.
    SecureDesktop,
    /// The foreground application could not be determined.
    UnknownApp,
    /// Whether the keyboard focus is in a password field could not be
    /// determined when a key was pressed.
    UnknownFocus,
    /// A reason this build does not know (written by a newer recorder).
    #[serde(other)]
    Other,
}

impl RedactionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PasswordField => "password_field",
            Self::BlockedApp => "blocked_app",
            Self::NotAllowedApp => "not_allowed_app",
            Self::SecureDesktop => "secure_desktop",
            Self::UnknownApp => "unknown_app",
            Self::UnknownFocus => "unknown_focus",
            Self::Other => "other",
        }
    }

    /// What the reason takes out of the recording.
    pub fn scope(self) -> RedactionScope {
        match self {
            Self::PasswordField | Self::UnknownFocus => RedactionScope::Keys,
            _ => RedactionScope::All,
        }
    }
}

/// How much is redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionScope {
    /// Key identities only. Video, audio, the mouse and window titles are
    /// recorded as usual.
    Keys,
    /// Everything: video frames are black, audio is silent, keys and mouse
    /// are counted but not recorded, application and title are replaced.
    All,
    #[serde(other)]
    Other,
}

impl RedactionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keys => "keys",
            Self::All => "all",
            Self::Other => "other",
        }
    }
}

impl RedactionRules {
    /// May this foreground window be recorded? `None`: yes. `window` is
    /// `None` when there is no foreground window or nothing could be
    /// found out about it.
    pub fn verdict(&self, window: Option<&WindowInfo<'_>>) -> Option<RedactionReason> {
        let Some(window) = window.filter(|w| !w.exe.trim().is_empty()) else {
            return Some(RedactionReason::UnknownApp);
        };
        if self.blocklist.iter().any(|r| r.matches(window)) {
            return Some(RedactionReason::BlockedApp);
        }
        if self.allow_only && !self.allowlist.iter().any(|r| r.matches(window)) {
            return Some(RedactionReason::NotAllowedApp);
        }
        None
    }

    /// Trim every rule and drop exact repeats (ignoring letter case),
    /// keeping the first.
    pub fn normalized(mut self) -> Self {
        fn tidy(list: &mut Vec<AppRule>) {
            let mut seen = std::collections::BTreeSet::new();
            list.retain_mut(|r| {
                r.exe = r.exe.trim().to_string();
                r.title = r.title.trim().to_string();
                seen.insert((r.exe.to_lowercase(), r.title.to_lowercase()))
            });
        }
        tidy(&mut self.blocklist);
        tidy(&mut self.allowlist);
        self
    }

    /// One sentence for the user when the rules cannot be used.
    pub fn validate(&self) -> Result<(), String> {
        for (name, list) in [
            ("list of programs that are never recorded", &self.blocklist),
            ("list of programs to record", &self.allowlist),
        ] {
            if list.len() > MAX_RULES {
                return Err(format!("The {name} can have at most {MAX_RULES} entries."));
            }
            for rule in list {
                rule.validate()?;
            }
        }
        if self.allow_only && self.allowlist.is_empty() {
            return Err(
                "Add at least one program to record, or turn off recording only listed programs: with an empty list nothing would be recorded."
                    .into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win<'a>(exe: &'a str, title: &'a str) -> WindowInfo<'a> {
        WindowInfo { exe, title }
    }

    #[test]
    fn a_rule_can_be_written_on_one_line() {
        assert_eq!(AppRule::parse(" notepad.exe "), AppRule::app("notepad.exe"));
        assert_eq!(
            AppRule::parse("msedge.exe: [InPrivate]"),
            AppRule::window("msedge.exe", "[InPrivate]")
        );
        // Only the first colon separates; the title keeps the rest.
        assert_eq!(
            AppRule::parse("app.exe:a: b"),
            AppRule::window("app.exe", "a: b")
        );
    }

    #[test]
    fn glob_matches_whole_strings_with_stars() {
        assert!(glob("abc", "abc"));
        assert!(!glob("abc", "abcd"));
        assert!(!glob("abc", "ab"));
        assert!(glob("*", ""));
        assert!(glob("*", "anything"));
        assert!(glob("a*c", "ac"));
        assert!(glob("a*c", "abbbc"));
        assert!(!glob("a*c", "abbbd"));
        assert!(glob("*private*", "x private browsing"));
        assert!(glob("a*b*c", "a1b2b3c"));
        assert!(!glob("a*b*c", "a1c2b"));
        assert!(glob("**a**", "a"));
        assert!(!glob("", "a"));
        assert!(glob("", ""));
        // No other character is special.
        assert!(glob("[inprivate]", "[inprivate]"));
        assert!(!glob("a?c", "abc"));
        assert!(glob("a.c", "a.c"));
        assert!(!glob("a.c", "abc"));
    }

    #[test]
    fn exe_names_match_without_regard_to_case_or_the_exe_suffix() {
        let rule = AppRule::app("KeePass.exe");
        assert!(rule.matches(&win("keepass.exe", "")));
        assert!(rule.matches(&win("KEEPASS.EXE", "Database.kdbx")));
        assert!(!rule.matches(&win("KeePassXC.exe", "")));
        assert!(!rule.matches(&win("notkeepass.exe", "")));
        let short = AppRule::app("  resolve ");
        assert!(short.matches(&win("Resolve.exe", "")));
        assert!(short.matches(&win("resolve", "")));
        assert!(!short.matches(&win("resolve.com", "")));
        let wild = AppRule::app("adobe*");
        assert!(wild.matches(&win("Adobe Premiere Pro.exe", "")));
        assert!(!wild.matches(&win("premiere.exe", "")));
        // Non-ASCII names fold too.
        assert!(AppRule::app("ÜBER.exe").matches(&win("über.exe", "")));
        // A rule or a window without a name matches nothing.
        assert!(!AppRule::app("").matches(&win("a.exe", "")));
        assert!(!AppRule::app("*").matches(&win("", "")));
    }

    #[test]
    fn title_patterns_narrow_a_rule_to_some_windows() {
        let rule = AppRule::window("msedge.exe", "[InPrivate]");
        assert!(rule.matches(&win(
            "msedge.exe",
            "New InPrivate tab - [InPrivate] - Microsoft Edge"
        )));
        assert!(rule.matches(&win("MSEDGE.EXE", "x - [inprivate] - y")));
        assert!(!rule.matches(&win("msedge.exe", "News - Microsoft Edge")));
        assert!(!rule.matches(&win("chrome.exe", "[InPrivate]")));
        let wild = AppRule::window("chrome.exe", "bank*login");
        assert!(wild.matches(&win("chrome.exe", "My Bank - Login - Google Chrome")));
        assert!(!wild.matches(&win("chrome.exe", "Login to my bank")));
    }

    #[test]
    fn the_default_rules_block_password_managers_and_private_windows_only() {
        let rules = RedactionRules::default();
        assert!(!rules.allow_only);
        let blocked = |exe: &str, title: &str| rules.verdict(Some(&win(exe, title)));
        assert_eq!(
            blocked("1password.exe", "1Password"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(
            blocked("KeePassXC.exe", ""),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(
            blocked("firefox.exe", "Mozilla Firefox Private Browsing"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(blocked("firefox.exe", "Mozilla Firefox"), None);
        assert_eq!(blocked("msedge.exe", "Start - Microsoft Edge"), None);
        assert_eq!(blocked("Adobe Premiere Pro.exe", "Project"), None);
        assert_eq!(blocked("explorer.exe", ""), None);
        assert!(rules.validate().is_ok());
    }

    #[test]
    fn a_window_that_cannot_be_named_is_never_clear() {
        for rules in [
            RedactionRules::default(),
            RedactionRules {
                blocklist: Vec::new(),
                allow_only: false,
                allowlist: Vec::new(),
            },
            RedactionRules {
                blocklist: Vec::new(),
                allow_only: true,
                allowlist: vec![AppRule::app("*.exe")],
            },
        ] {
            assert_eq!(rules.verdict(None), Some(RedactionReason::UnknownApp));
            assert_eq!(
                rules.verdict(Some(&win("", "Some title"))),
                Some(RedactionReason::UnknownApp)
            );
            assert_eq!(
                rules.verdict(Some(&win("  ", ""))),
                Some(RedactionReason::UnknownApp)
            );
        }
    }

    #[test]
    fn allow_only_mode_blocks_everything_not_listed_and_the_blocklist_still_wins() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::window("resolve.exe", "secret")],
            allow_only: true,
            allowlist: vec![
                AppRule::app("Resolve.exe"),
                AppRule::window("chrome.exe", "Tutorial"),
            ],
        };
        let v = |exe: &str, title: &str| rules.verdict(Some(&win(exe, title)));
        assert_eq!(v("resolve.exe", "Project 1"), None);
        assert_eq!(
            v("resolve.exe", "Secret project"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(v("chrome.exe", "Editing tutorial - Google Chrome"), None);
        assert_eq!(
            v("chrome.exe", "Mail - Google Chrome"),
            Some(RedactionReason::NotAllowedApp)
        );
        assert_eq!(v("explorer.exe", ""), Some(RedactionReason::NotAllowedApp));
        // The same rules without the mode: only the blocklist applies.
        let open = RedactionRules {
            allow_only: false,
            ..rules.clone()
        };
        assert_eq!(open.verdict(Some(&win("explorer.exe", ""))), None);
    }

    #[test]
    fn rules_are_validated_and_normalized() {
        let ok = RedactionRules::default();
        assert!(ok.validate().is_ok());
        let bad = |rule: AppRule| RedactionRules {
            blocklist: vec![rule],
            ..RedactionRules::default()
        };
        assert!(bad(AppRule::app("")).validate().is_err());
        assert!(bad(AppRule::app("   ")).validate().is_err());
        assert!(bad(AppRule::app(r"C:\Tools\a.exe")).validate().is_err());
        assert!(bad(AppRule::app("*")).validate().is_err());
        assert!(bad(AppRule::app("*.*")).validate().is_err());
        assert!(bad(AppRule::app("a\u{7}.exe")).validate().is_err());
        assert!(bad(AppRule::app(&"a".repeat(MAX_EXE_CHARS + 1)))
            .validate()
            .is_err());
        assert!(
            bad(AppRule::window("a.exe", &"t".repeat(MAX_TITLE_CHARS + 1)))
                .validate()
                .is_err()
        );
        assert!(bad(AppRule::app("*.exe")).validate().is_ok());
        let empty_allow = RedactionRules {
            allow_only: true,
            ..RedactionRules::default()
        };
        assert!(empty_allow.validate().is_err());
        let too_many = RedactionRules {
            blocklist: vec![AppRule::app("a.exe"); MAX_RULES + 1],
            ..RedactionRules::default()
        };
        assert!(too_many.validate().is_err());

        let messy = RedactionRules {
            blocklist: vec![
                AppRule::app(" a.exe "),
                AppRule::app("A.EXE"),
                AppRule::window("a.exe", " x "),
            ],
            allow_only: false,
            allowlist: vec![AppRule::app("b.exe"), AppRule::app("b.exe")],
        }
        .normalized();
        assert_eq!(
            messy.blocklist,
            vec![AppRule::app("a.exe"), AppRule::window("a.exe", "x")]
        );
        assert_eq!(messy.allowlist, vec![AppRule::app("b.exe")]);
    }

    #[test]
    fn rules_and_reasons_have_a_stable_wire_form() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::app("a.exe"), AppRule::window("b.exe", "t")],
            allow_only: true,
            allowlist: vec![AppRule::app("c.exe")],
        };
        let j = serde_json::to_value(&rules).unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "blocklist": [{"exe": "a.exe"}, {"exe": "b.exe", "title": "t"}],
                "allow_only": true,
                "allowlist": [{"exe": "c.exe"}],
            })
        );
        assert_eq!(serde_json::from_value::<RedactionRules>(j).unwrap(), rules);
        // A settings file from before the feature: the defaults.
        let old: RedactionRules = serde_json::from_str("{}").unwrap();
        assert_eq!(old, RedactionRules::default());
        for reason in [
            RedactionReason::PasswordField,
            RedactionReason::BlockedApp,
            RedactionReason::NotAllowedApp,
            RedactionReason::SecureDesktop,
            RedactionReason::UnknownApp,
            RedactionReason::UnknownFocus,
        ] {
            let text = serde_json::to_value(reason).unwrap();
            assert_eq!(text, reason.as_str());
            assert_eq!(
                serde_json::to_value(reason.scope()).unwrap(),
                reason.scope().as_str()
            );
        }
        let newer: RedactionReason = serde_json::from_str("\"gaze\"").unwrap();
        assert_eq!(newer, RedactionReason::Other);
        assert_eq!(newer.scope(), RedactionScope::All);
        assert_eq!(RedactionReason::PasswordField.scope(), RedactionScope::Keys);
        assert_eq!(RedactionReason::UnknownFocus.scope(), RedactionScope::Keys);
        assert_eq!(RedactionReason::UnknownApp.scope(), RedactionScope::All);
    }
}
